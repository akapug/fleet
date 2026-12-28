//! A seat started again opens in the pane it had, so the window keeps the layout its owner made.
//!
//! Orca keeps a tab whose process ended, and after a restart it wakes each tab in front as a bare shell. Its handles are
//! new then, but `tabId` and `leafId` stay, so a seat's record keeps `<tabId>:<leafId>` (`pane_key`). The runtime's
//! `terminal.create` with those two ids starts a command in that very pane, one half of a split included; the CLI's
//! `terminal create` has no such option, so all of this goes over the runtime socket.
//!
//! A seat whose old tab stands under another folder than the one its start is placed in (its project got a group of its own)
//! opens in the new folder, and its old tab is closed once the new one runs.
//!
//! Three rules hold everywhere here. A start ends a pane's process only when it is proven to be an idle shell. A seat never
//! runs twice: after a create whose answer did not come, nothing else is started. And "not yet" is never "no": a stop takes
//! time, and so does the list that shows it, so a pane told to end is looked at until it is empty or its bound is over.

use super::*;
use fleetd_infra::regex::{python, Regex};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Instant;

/// `seats.start_confirm_poll_s`'s shipped value, used when the setting does not read.
const POLL_S_DEFAULT: f64 = 0.5;

/// The settings this part of the adapter reads.
pub(super) struct SamePane {
    /// `seats.orca_seat_pane` is `reuse`.
    reuse: bool,
    /// `seats.orca_dead_tabs` is `close`.
    close_dead_tabs: bool,
    /// `seats.start_confirm_poll_s`: how often a shell that just woke is looked at again.
    pub(super) poll_s: f64,
    /// `seats.shell_prompts`, each with one or two spaces and text after it: a line typed and not sent.
    typed: Vec<Regex>,
}

/// Shell prompt regexes matched at the start of a line to detect typed, unsent shell commands.
const SHELL_PROMPTS: [&str; 5] = [
    r"(?:.*\s)?[$%#❯]",
    r"(?:.*\s)?[\w.@-]+@[\w.-]+:[^$#%]*[$#%]",
    r"(?:.*\s)?\[[^\]]*\][$#%]",
    r"[A-Za-z][\w.-]*[$#%]",
    r"[\w.-]+@[\w.-]+ [^>]*>",
];

impl SamePane {
    pub(super) fn read(settings: &dyn Settings) -> Self {
        SamePane {
            reuse: settings.text("seats.orca_seat_pane").map_or(true, |w| w != "new"),
            // A setting that does not read closes nothing.
            close_dead_tabs: settings.text("seats.orca_dead_tabs").is_ok_and(|w| w == "close"),
            poll_s: settings.number("seats.start_confirm_poll_s").ok().filter(|s| *s > 0.0).unwrap_or(POLL_S_DEFAULT),
            typed: SHELL_PROMPTS.iter().filter_map(|p| python(&format!("^(?:{p}) {{1,2}}\\S")).ok()).collect(),
        }
    }
}

/// What the runtime made of one request.
pub(super) enum Asked {
    Answered(Value),
    /// Orca answered no.
    Refused(HostError),
    /// The request never left this process.
    Unsent,
    /// The request left and no answer came, so whether it was done is unknown.
    Unknown(HostError),
}

/// Orca signalled the process and still listed it right after, so it may end yet: the one refusal of terminal.stopExact that
/// comes after its signal (1.4.310 `stopExactTerminalsForWorktree`; every other one is thrown before it).
const SIGNALLED: &str = "terminal_exact_stop_failed";

/// What became of a pane whose process was told to end.
enum Emptied {
    /// Its list row: the tab stands with no process in it.
    Empty(Value),
    /// The tab stands, and another process is in it.
    Reused,
    /// The tab is gone.
    Gone,
    /// The process is still there at the deadline, or Orca stopped answering.
    NotYet,
}

/// What a start in the seat's old pane came to.
pub(super) enum InPlace {
    /// Nothing was started: the caller opens a new tab.
    NewTab,
    /// The reply's `terminal`: the seat was started.
    Started(Value),
    /// Nothing more may be started.
    Failed(HostError),
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn is(row: &Value, key: &str, want: bool) -> bool {
    row.get(key).and_then(Value::as_bool) == Some(want)
}

/// The lasting key of the pane a create made, from its own reply.
pub(super) fn made_key(reply: &Value) -> Option<String> {
    let made = reply.get("terminal")?;
    Some(text(made, "paneKey")).filter(|k| k.contains(':')).map(str::to_owned).or_else(|| tab_leaf(made))
}

/// `<tabId>:<leafId>` of a list row, when it names both.
fn tab_leaf(row: &Value) -> Option<String> {
    let (tab, leaf) = (text(row, "tabId"), text(row, "leafId"));
    (!tab.is_empty() && !leaf.is_empty()).then(|| format!("{tab}:{leaf}"))
}

/// The lasting key of the pane a list row shows. A parked pane's is the one Orca recorded for it; an orphan whose tab is
/// gone has none.
pub(super) fn pane_key(row: &Value) -> Option<String> {
    if is(row, "orphaned", true) {
        return Some(text(row, "recordedPaneKey")).filter(|k| k.contains(':') && is(row, "connected", true)).map(str::to_owned);
    }
    tab_leaf(row)
}

/// Orca itself says the pane holds no process. A row that does not say it is not dead. An agent stopped with its tab kept is
/// put to sleep: Orca still calls its pane connected and names the agent, and says its process exited.
pub(super) fn dead(row: &Value) -> bool {
    (is(row, "connected", false) || text(row, "verdict") == "exited") && row.get("ptyId").is_some_and(Value::is_null)
}

/// Whether the pane of `row` stands under another folder than `place`. One whose folder Orca does not name is not elsewhere.
fn elsewhere(row: &Value, place: Option<&str>) -> bool {
    let Some(place) = place.filter(|p| !p.is_empty()) else { return false };
    let named = Some(text(row, "worktreePath")).filter(|p| !p.is_empty()).map(str::to_owned).or_else(|| named_folder(row));
    named.is_some_and(|at| normalize(&at) != normalize(place))
}

/// `line` run from the seat's own folder, whatever folder the pane opens in.
pub(super) fn entered(cwd: &str, line: &str) -> String {
    format!("cd {} && {{ {line}; }}", shlex_quote(cwd))
}

/// The line the shell is at on a `terminal.read` screen: its last row with text, with the rows a long line or an unfinished
/// command began in (Orca marks a row that goes on from the one above `wrapped`, and a shell asks for the rest with `>`).
fn last_line(screen: &Value) -> Option<String> {
    let rows: Vec<&str> = screen.get("tail")?.as_array()?.iter().map(Value::as_str).collect::<Option<_>>()?;
    let mark = |i: usize, key: &str| screen.get("tailRows").and_then(|m| m.get(i)).and_then(|m| m.get(key));
    let last = rows.iter().rposition(|r| !r.trim().is_empty())?;
    let goes_on = |i: &usize| mark(*i, "wrapped").and_then(Value::as_bool) == Some(true) || rows[*i].starts_with('>');
    let first = (0..=last).rev().find(|i| !goes_on(i))?;
    // Orca cuts the spaces at a row's end and counts them.
    let cut = |i: usize| " ".repeat(mark(i, "trailingSpaces").and_then(Value::as_u64).map_or(0, |n| n.min(1) as usize));
    Some((first..=last).map(|i| format!("{}{}", rows[i], cut(i))).collect())
}

/// Whether `row` is a tab this seat left behind: in worktree `worktree`, not the pane `used`, with no process or with one
/// that Orca names no agent ([`Orca::bare_shell`] judges that one), the only pane of its tab, and titled exactly as fleet
/// titles this seat's panes.
fn left_behind(rows: &[Value], row: &Value, worktree: &str, used: &str, titles: &[String]) -> bool {
    let a_shell = || is(row, "connected", true) && is(row, "orphaned", false) && row.get("agentIdentity").is_none_or(Value::is_null);
    (dead(row) || a_shell())
        && text(row, "worktreeId") == worktree
        && tab_leaf(row).is_some_and(|key| key != used)
        && rows.iter().filter(|r| text(r, "tabId") == text(row, "tabId")).count() == 1
        && titles.iter().any(|t| !t.is_empty() && t == text(row, "title"))
        && !text(row, "handle").is_empty()
}

impl Orca {
    pub(super) fn ask(&self, runtime: &Path, method: &str, params: Value) -> Asked {
        self.ask_within(runtime, method, params, self.host_timeout_s)
    }

    fn ask_within(&self, runtime: &Path, method: &str, params: Value, within_s: f64) -> Asked {
        let got = RuntimeMeta::read(runtime).and_then(|meta| meta.exchange(method, Some(params), None, within_s.min(self.host_timeout_s).max(0.1)));
        if !matches!(&got, Err(f) if !f.sent) {
            RUNTIME_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            note_verb(&method.replace('.', " "), false);
        }
        match got {
            Ok(reply) => Asked::Answered(reply),
            Err(f) if f.refused => Asked::Refused(f.err),
            Err(f) if !f.sent => Asked::Unsent,
            Err(f) => Asked::Unknown(f.err),
        }
    }

    /// The runtime's fresh `terminal.list` reply and its rows, or None when it did not read.
    pub(super) fn look(&self, runtime: &Path, within_s: f64) -> Option<(Value, Vec<Value>)> {
        let Asked::Answered(reply) = self.ask_within(runtime, "terminal.list", json!({"includeVisualLayouts": true}), within_s) else { return None };
        let rows = reply.get("terminals")?.as_array()?.clone();
        Some((reply, rows))
    }

    /// The one row of pane `key`. `None`: the list did not read, or names the pane twice. `Some(None)`: no such pane.
    fn look_at(&self, runtime: &Path, key: &str, within_s: f64) -> Option<Option<(Value, Option<i64>)>> {
        let (reply, rows) = self.look(runtime, within_s)?;
        let mut found = rows.into_iter().filter(|r| tab_leaf(r).as_deref() == Some(key));
        let Some(row) = found.next() else { return Some(None) };
        if found.next().is_some() {
            return None;
        }
        let leader = self.panes_in(&reply).ok()?.into_iter().find(|p| p.handle == text(&row, "handle")).and_then(|p| p.leader);
        Some(Some((row, leader)))
    }

    /// Whether the pane's process is a shell with nothing under it and nothing to start. `None` when Orca did not say.
    fn idle_shell(&self, runtime: &Path, handle: &str) -> Option<bool> {
        let Asked::Answered(reply) = self.ask(runtime, "terminal.inspectProcess", json!({"terminal": handle})) else { return None };
        let process = reply.get("process")?;
        // A shell that was given a command it has not started has no children either; only then does Orca leave out
        // `idleShellProven`.
        Some(is(process, "idleShellProven", true) && is(process, "hasChildProcesses", false) && text(process, "childProcessEvidence") == "no-children")
    }

    /// Whether the current screen shows an unsent draft or a configured prompt with text after it, or `None` if unread.
    fn typed_line(&self, runtime: &Path, handle: &str) -> Option<bool> {
        let Asked::Answered(shown) = self.ask(runtime, "terminal.read", json!({"terminal": handle, "screen": true})) else { return None };
        let screen = shown.get("terminal")?;
        // A screen request can answer with a stream-only fallback, which does not show the current input.
        if text(screen, "source") != "screen" {
            return None;
        }
        // Orca removes the draft it recognizes from the screen's rows and supplies it separately.
        if let Some(draft) = screen.get("draft") {
            if !draft.as_str()?.is_empty() {
                return Some(true);
            }
        }
        let line = last_line(screen)?;
        Some(self.same_pane.typed.iter().any(|p| p.is_match(&line)))
    }

    /// End exactly the process of pane `key`, as `row` names it, and keep its tab: what became of the pane by `deadline`.
    /// `Err`: Orca ended nothing, and why.
    fn stop_exact(&self, runtime: &Path, key: &str, row: &Value, deadline: Instant) -> Result<Emptied, HostError> {
        forget_screens(&self.screen_key(), Some(text(row, "handle")));
        let left_s = || deadline.saturating_duration_since(Instant::now()).as_secs_f64();
        let asked = self.ask_within(runtime, "terminal.stopExact", json!({
            "worktree": format!("id:{}", text(row, "worktreeId")), "expectedPtyIds": [text(row, "ptyId")], "targetOnly": true, "keepHistory": true,
        }), left_s());
        let refused = match asked {
            Asked::Refused(err) if !err.to_string().contains(SIGNALLED) => Some(err),
            Asked::Unsent => Some(HostError::unreadable("Orca's runtime did not answer")),
            _ => None,
        };
        let mut answered = Instant::now();
        loop {
            match self.look_at(runtime, key, left_s()) {
                Some(None) => return Ok(Emptied::Gone),
                Some(Some((now, _))) if dead(&now) => return Ok(Emptied::Empty(now)),
                // Its process is gone and another is there: Orca wakes a shell in a tab that is in front.
                Some(Some((now, _))) if !text(&now, "ptyId").is_empty() && text(&now, "ptyId") != text(row, "ptyId") => return Ok(Emptied::Reused),
                Some(Some(_)) => answered = Instant::now(),
                None => {}
            }
            if let Some(err) = refused {
                return Err(err);
            }
            // An Orca that stays silent for the host's own wait is not asked to the end of a longer bound.
            if left_s() <= 0.0 || answered.elapsed().as_secs_f64() >= self.host_timeout_s {
                return Ok(Emptied::NotYet);
            }
            sleep_short(self.same_pane.poll_s.min(left_s()));
        }
    }

    /// The seat's old pane with no process in it, ready to start in. An idle shell there is ended only after a screen read
    /// finds no known typed line. Retry a busy shell or unread screen within the existing host wait; otherwise leave it alone.
    /// A pane `want` does not take is left alone too.
    fn free_pane(&self, runtime: &Path, had: &HadPane, want: &dyn Fn(&Value) -> bool) -> Option<Value> {
        let deadline = Instant::now() + safe_duration_secs(start_wait_cap(self.host_timeout_s), 0.0);
        loop {
            let (row, leader) = self.look_at(runtime, &had.key, self.host_timeout_s)??;
            if text(&row, "worktreeId").is_empty() || !want(&row) {
                return None;
            }
            if dead(&row) {
                return Some(row);
            }
            let handle = text(&row, "handle");
            let an_agent = row.get("agentIdentity").is_some_and(|v| !v.is_null());
            let held = had.held_handles.contains(handle) || leader.is_some_and(|l| had.held_leaders.contains(&l));
            let there = is(&row, "connected", true) && !text(&row, "ptyId").is_empty();
            // The seat's own program has ended, so what Orca still names here is that program, or the shell it ran under.
            let settling = had.ended.as_deref() == Some(handle);
            if held || handle.is_empty() || is(&row, "orphaned", true) || (!settling && (an_agent || !there)) {
                return None;
            }
            let idle = match self.idle_shell(runtime, handle) {
                None if !settling => return None,
                said => there && said == Some(true),
            };
            if idle {
                match self.typed_line(runtime, handle) {
                    // A shell that just woke shows the screen from before the restart, which ends in an old command, until it
                    // writes. Until then Orca has no `lastOutputAt` for it, and the line may be no one's now: look again.
                    Some(true) if row.get("lastOutputAt").is_some_and(Value::is_null) => {}
                    Some(true) => return None,
                    Some(false) if Instant::now() < deadline => match self.stop_exact(runtime, &had.key, &row, deadline) {
                        Ok(Emptied::Empty(row)) => return Some(row),
                        Ok(Emptied::Reused) => {} // A shell woke in its place: judge that one.
                        _ => return None,
                    },
                    Some(false) => return None,
                    None => {} // Read again only through the fresh list and idle proof, never a retained row.
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            sleep_short(self.same_pane.poll_s.min(remaining.as_secs_f64()));
            if Instant::now() >= deadline {
                return None;
            }
        }
    }

    /// Close the tab a seat left under another folder than the one it now runs in, pane `used`: only its own old pane, by
    /// its lasting key, freed by the same proofs as for a start in it, alone in its tab, and only while the new pane runs.
    pub(super) fn close_moved_from(&self, start: &Start, used: &str) -> Option<String> {
        let had = start.had.as_ref().filter(|h| self.same_pane.reuse && self.same_pane.close_dead_tabs && !h.key.is_empty() && h.key != used)?;
        let runtime = self.runtime()?;
        let place = start.place.as_deref();
        let (_, rows) = self.look(&runtime, self.host_timeout_s)?;
        let runs = rows.iter().any(|r| tab_leaf(r).as_deref() == Some(used) && is(r, "connected", true) && !text(r, "ptyId").is_empty());
        let tab = had.key.split(':').next().unwrap_or_default();
        if !runs || rows.iter().filter(|r| text(r, "tabId") == tab).count() != 1 { return None; }
        let row = self.free_pane(&runtime, had, &|row| elsewhere(row, place))?;
        let from = text(&row, "worktreePath");
        match self.ask(&runtime, "terminal.close", json!({"terminal": text(&row, "handle")})) {
            Asked::Answered(_) => Some(format!("it moved here from {from}, where its old tab is closed")),
            Asked::Refused(err) | Asked::Unknown(err) => Some(format!("it moved here from {from}, where its old tab did not close ({err})")),
            Asked::Unsent => Some(format!("it moved here from {from}, where its old tab did not close (Orca's runtime did not answer)")),
        }
    }

    /// Start the seat in the pane its record names, when that pane is there, free and under the folder this start is placed in.
    pub(super) fn start_in_place(&self, start: &Start) -> InPlace {
        let Some(had) = start.had.as_ref().filter(|h| self.same_pane.reuse && !h.key.is_empty()) else { return InPlace::NewTab };
        let Some(runtime) = self.runtime() else { return InPlace::NewTab };
        let Some(row) = self.free_pane(&runtime, had, &|row| !elsewhere(row, start.place.as_deref())) else { return InPlace::NewTab };
        forget_screens(&self.screen_key(), None);
        match self.ask(&runtime, "terminal.create", json!({
            "worktree": format!("id:{}", text(&row, "worktreeId")), "title": start.title, "command": entered(&start.cwd, &start.line),
            "tabId": text(&row, "tabId"), "leafId": text(&row, "leafId"),
        })) {
            Asked::Answered(reply) => {
                let made = reply.get("terminal").cloned().unwrap_or_default();
                // A process came to life there first: Orca showed it and ran nothing.
                if is(&made, "isReattach", true) { InPlace::NewTab } else { InPlace::Started(reply) }
            }
            Asked::Unsent => InPlace::NewTab,
            // Orca said no. A new tab is safe only while the old pane is gone or still empty.
            Asked::Refused(err) => match self.look_at(&runtime, &had.key, self.host_timeout_s) {
                Some(None) => InPlace::NewTab,
                Some(Some((row, _))) if dead(&row) => InPlace::NewTab,
                _ => InPlace::Failed(err),
            },
            Asked::Unknown(err) => InPlace::Failed(HostError::unreadable(format!(
                "whether {} started in its old tab is UNKNOWN: Orca took the request and no answer came ({err}); nothing else was started, so it never runs twice. Look at its tab before starting it again", start.seat
            ))),
        }
    }

    /// As for a start in this pane, an idle shell can still hold a draft. Read it before the final list, so that a
    /// split, a change of process or more output during these calls invalidates the inspection.
    fn bare_shell(&self, runtime: &Path, row: &Value) -> bool {
        let handle = text(row, "handle");
        !text(row, "ptyId").is_empty() && self.idle_shell(runtime, handle) == Some(true) && self.typed_line(runtime, handle) == Some(false)
    }

    /// Close the old tabs the seat left behind in the worktree of pane `used` (`seats.orca_dead_tabs`), each right after a
    /// fresh list still shows it dead, or a fresh look still shows it a bare shell. `used` is the pane the seat now runs
    /// in; with `ended`, the seat is closed and `used` is the dead pane it was last in, so it closes too and only panes
    /// with no process do. Answers the words for the caller's line; a refusal never fails the start or the close.
    pub(super) fn close_left_behind(&self, titles: &[String], used: &str, ended: bool) -> String {
        let Some(runtime) = self.runtime().filter(|_| self.same_pane.close_dead_tabs) else { return String::new() };
        let silent = || if ended { "Orca's runtime did not answer, so its empty tab may still be open".to_owned() } else { String::new() };
        let Some((_, rows)) = self.look(&runtime, self.host_timeout_s) else { return silent() };
        let Some(running) = rows.iter().find(|r| tab_leaf(r).as_deref() == Some(used) && if ended { dead(r) } else { is(r, "connected", true) }) else { return String::new() };
        let worktree = text(running, "worktreeId");
        if worktree.is_empty() || (!ended && text(running, "ptyId").is_empty()) { return String::new(); }
        let used = if ended { "" } else { used };
        let same = |a: &Value, b: &Value| ["tabId", "leafId", "handle", "ptyId", "incarnationId", "worktreeId", "connected"].iter().all(|k| a.get(*k) == b.get(*k));
        let (mut closed, mut refused) = (0, Vec::new());
        for old in rows.iter().filter(|r| left_behind(&rows, r, worktree, used, titles)) {
            if !dead(old) && (ended || !self.bare_shell(&runtime, old)) { continue; }
            let Some((reply, fresh)) = self.look(&runtime, self.host_timeout_s) else {
                if ended { refused.push("Orca's runtime did not answer".to_owned()); }
                break;
            };
            if !ended && !fresh.iter().any(|r| same(running, r)) { break; }
            let Some(row) = fresh.iter().find(|r| same(old, r) && left_behind(&fresh, r, worktree, used, titles)) else { continue };
            if !dead(row) {
                if ended { continue; }
                if row.get("lastOutputAt") != old.get("lastOutputAt") { continue; }
                let Ok(panes) = self.panes_in(&reply) else { continue };
                let Some(leader) = panes.iter().find(|p| p.handle == text(row, "handle")).and_then(|p| p.leader) else { continue };
                if !super::super::leaders::read_time_at_start(leader, &self.proc_root) { continue; }
            }
            match self.ask(&runtime, "terminal.close", json!({"terminal": text(row, "handle")})) {
                Asked::Answered(reply) if reply.get("close").and_then(|c| c.get("ptyStopVerdict")).and_then(Value::as_str) != Some("live") => closed += 1,
                Asked::Answered(_) => refused.push("Orca says it is live".to_owned()),
                Asked::Refused(err) | Asked::Unknown(err) => refused.push(err.to_string()),
                Asked::Unsent => refused.push("Orca's runtime did not answer".to_owned()),
            }
        }
        let kind = if ended { "empty" } else { "old dead" };
        let tabs = |n: usize| format!("{n} {kind} tab{} of its", if n == 1 { "" } else { "s" });
        let mut said = String::new();
        if closed > 0 {
            said.push_str(&format!("; closed {}", tabs(closed)));
        }
        if let Some(why) = refused.first() {
            said.push_str(&format!("; {} did not close ({why})", tabs(refused.len())));
        }
        said
    }

    /// End the pane's process and keep its tab, looking for at most `within_s`. `Err`: Orca ended nothing here, and why, so
    /// the caller closes the pane instead.
    pub(super) fn stopped_in_place(&self, handle: &str, within_s: f64) -> Result<Stopped, String> {
        let deadline = Instant::now() + safe_duration_secs(within_s, 0.0);
        let Some(runtime) = self.runtime() else { return Err("Orca's runtime is not here".to_owned()) };
        if !self.same_pane.reuse {
            return Err("seats.orca_seat_pane is new".to_owned());
        }
        let Some((_, rows)) = self.look(&runtime, within_s) else { return Err("Orca's list did not read".to_owned()) };
        let named = rows.iter().find(|r| text(r, "handle") == handle).filter(|r| is(r, "connected", true) && !is(r, "orphaned", true) && !text(r, "ptyId").is_empty() && !text(r, "worktreeId").is_empty());
        let Some((row, key)) = named.and_then(|r| Some((r, tab_leaf(r)?))) else { return Err("Orca names no tab of it".to_owned()) };
        match self.stop_exact(&runtime, &key, row, deadline) {
            Ok(Emptied::Empty(_) | Emptied::Reused) => Ok(Stopped::InPlace),
            Ok(Emptied::NotYet) => Ok(Stopped::NotYet),
            Ok(Emptied::Gone) => Ok(Stopped::Closed("its tab went with its process".to_owned())),
            Err(err) => Err(err.to_string()),
        }
    }
}
