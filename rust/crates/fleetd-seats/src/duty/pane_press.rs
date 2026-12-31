
use super::*;
use crate::cliprompt::screen_mark;

#[cfg(test)]
#[path = "pane_press_tests.rs"]
mod tests;

/// What was pressed.
#[derive(Clone, Copy, Debug)]
pub enum Press<'a> {
    Key(&'a str),
    Line(&'a str),
}

/// What went in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressDone {
    pub said: String,
    /// The line as it went in, control characters out.
    pub line: Option<String>,
    /// The window's mark after the press.
    pub mark: String,
}

/// Why nothing went in: a word for the page's script and the words for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressRefused {
    pub code: &'static str,
    pub why: String,
}

fn no(code: &'static str, why: impl Into<String>) -> PressRefused {
    PressRefused { code, why: why.into() }
}

fn changed() -> PressRefused {
    no("changed", "It changed, look again. Nothing was typed.")
}

fn gone(seat: &str) -> PressRefused {
    no("gone", format!("The window of {seat} is gone. Nothing was typed."))
}

/// `raw` as it goes into a window: one line, control characters out, a tab as a space.
pub fn pressed_line(raw: &str) -> Result<String, PressRefused> {
    if raw.contains(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']) {
        return Err(no("newline", "One line only: take the line break out. Nothing was typed."));
    }
    let line: String = raw.chars().map(|c| if c == '\t' { ' ' } else { c }).filter(|c| !c.is_control()).collect();
    let line = line.trim();
    if line.is_empty() { return Err(no("empty", "There are no words to type.")); }
    Ok(line.to_owned())
}

/// The keys that act on what stands in the window, so they go in only under the mark it still has.
const ON_WHAT_STANDS: [&str; 3] = ["enter", "up", "down"];
/// How long one Enter on a question or a list is remembered, for a window that has not drawn it yet.
const SPENT: std::time::Duration = std::time::Duration::from_secs(10);

/// Each window's last Enter on a question or a list: the mark it went in under, and when.
type Spent = std::collections::BTreeMap<(PathBuf, String), (String, std::time::Instant)>;

impl SeatsDuty {
    /// Whether a program of the agent of `record` runs in the foreground of the terminal whose session `leader` leads. One
    /// that is stopped or sent behind its shell is not in front, and what does not read proves nothing.
    fn agent_in_front(&self, record: &Map<String, Value>, leader: i64) -> bool {
        use crate::census::{classify, Kind, ProcFs};
        let proc = crate::census::RealProc { root: self.proc_root.clone() };
        let vendored = crate::census::vendor_names(record).into_iter().collect();
        proc.list().unwrap_or_default().iter().filter_map(|name| name.parse::<i32>().ok()).any(|pid| {
            let Ok(Some(stat)) = proc.stat(pid) else { return false };
            if i64::from(stat.session) != leader { return false; }
            // `... (comm) state ppid pgrp session tty_nr tpgid ...`
            let raw = proc.file(pid, "stat").unwrap_or_default();
            let fields: Vec<&[u8]> = raw.rsplit(|b| *b == b')').next().unwrap_or_default().split(u8::is_ascii_whitespace).filter(|f| !f.is_empty()).collect();
            if fields.get(2).is_none() || fields.get(2) != fields.get(5) { return false; }
            let args = proc.file(pid, "cmdline").unwrap_or_default();
            let argv0 = args.split(|b| *b == 0).next().map(String::from_utf8_lossy);
            matches!(classify(&stat.comm, proc.link(pid, "exe").ok().as_deref(), argv0.as_deref(), &vendored), Kind::Anthropic | Kind::Codex | Kind::Vendor)
        })
    }

    /// Press `press` in `seat`'s window, made on the screen marked `mark`.
    pub fn press_in_pane(&self, call: &Call<'_>, seat: &str, mark: &str, press: Press<'_>) -> Result<PressDone, PressRefused> {
        if let Err(ans) = require_manage(self, call, "fleet seat key", Some(seat)) {
            return Err(no("refused", [ans.lines, ans.notes].concat().join(" ")));
        }
        let record = self.register().get_map(seat).map_err(|e| no("refused", format!("The agent's record did not read: {e}")))?;
        let word = |key: &str| record.as_ref().and_then(|r| r.get(key)).and_then(Value::as_str).filter(|s| !s.is_empty());
        let pane_host = word("pane_host");
        let node = crate::host::split(pane_host.unwrap_or("")).1;
        // Another computer's processes cannot be read, so nothing proves the agent still runs in its window there.
        if crate::duty::is_guest(&self.global_dir, seat) || node.is_some() {
            return Err(no("elsewhere", format!("{seat} runs on another computer, so its window is not reached from here. Nothing was typed.")));
        }
        let handle = word("handle").ok_or_else(|| gone(seat))?.to_owned();
        let host = resolve_host(self, pane_host, "key").map_err(|e| no("refused", e))?;
        // A pane that holds a bare shell now would run a line as a command, whatever its screen still shows.
        let panes = host.list(None).map_err(|e| no("refused", format!("The window list did not read, nothing was typed: {e}")))?;
        let pane = panes.iter().find(|p| p.handle == handle && p.alive && !p.shell).ok_or_else(|| gone(seat))?;
        let shell_in_front = pane.command.as_deref().is_some_and(|c| crate::desk::SHELLS.contains(&c.trim_start_matches('-')));
        // A shell's name alone is not enough: a wrapper that runs the agent has it too.
        if shell_in_front && !record.as_ref().zip(pane.leader).is_some_and(|(record, leader)| self.agent_in_front(record, leader)) {
            return Err(gone(seat));
        }
        let read = || host.tail(&handle, crate::host::SUBMIT_TAIL_LINES).map(|screen| screen_mark(&screen)).map_err(|_| gone(seat));
        match press {
            Press::Line(raw) => {
                let line = pressed_line(raw)?;
                let now = read()?;
                if !now.plain_box && now.mark != mark { return Err(changed()); }
                // As fleet's own lines go, so it waits at a box nobody sees and asks one holding words whose they are.
                match seat_type_line(self, seat, &line, true) {
                    TypeAs::Sent(_) => Ok(PressDone { said: format!("Typed into the window of {seat}."), line: Some(line), mark: read().map_or(now.mark, |m| m.mark) }),
                    TypeAs::Held(why) => Err(no("held", format!("Nothing was typed: {why}"))),
                    TypeAs::Refused(why) if [crate::host::PERSONS_LINE, HOLDS_TEXT, "a person is present"].iter().any(|w| why.contains(w)) => {
                        Err(no("half_typed", format!("A person's half-typed words stand in the box of {seat}. Nothing was typed.")))
                    }
                    TypeAs::Refused(why) => Err(no("refused", why)),
                    TypeAs::Usage => Err(no("empty", "There are no words to type.")),
                }
            }
            Press::Key(name) => {
                let name = crate::host::keys::name_of(name);
                if crate::host::keys::key_bytes(&name).is_none() {
                    return Err(no("bad_key", format!("{name:?} is not a key that is typed ({}).", key_names(", "))));
                }
                // One key at a time, so a second device reads what the first one left.
                static KEYS: std::sync::Mutex<Spent> = std::sync::Mutex::new(Spent::new());
                let mut spent = KEYS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let now = read()?;
                let held = ON_WHAT_STANDS.contains(&name.as_str());
                let at = (self.global_dir.clone(), seat.to_owned());
                let again = name == "enter" && !now.plain_box && spent.get(&at).is_some_and(|(was, when)| *was == now.mark && when.elapsed() < SPENT);
                if held && (now.mark != mark || again) { return Err(changed()); }
                let said = seat_key_as(self, call, &[seat.to_owned(), name.clone()], true).map_err(|r| no("refused", r.detail.unwrap_or_else(|| r.reason.to_owned())))?;
                if said.rc != 0 { return Err(no("refused", [said.lines, said.notes].concat().join(" "))); }
                if name == "enter" && !now.plain_box { spent.insert(at, (now.mark.clone(), std::time::Instant::now())); }
                let settle_s = self.timings.submit_settle_s.unwrap_or(crate::host::SUBMIT_SETTLE_S_DEFAULT);
                let began = std::time::Instant::now();
                let mut after = read().map_or_else(|_| now.mark.clone(), |m| m.mark);
                while held && after == now.mark && began.elapsed().as_secs_f64() < settle_s {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    after = read().map_or_else(|_| now.mark.clone(), |m| m.mark);
                }
                Ok(PressDone { said: format!("{} went into the window of {seat}.", crate::host::keys::word(&name)), line: None, mark: after })
            }
        }
    }
}
