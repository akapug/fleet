//! Maps fleet's pane verbs (`list`, `start`, `send`, `tail`, `stop`, `title`, `replace`,
//! `worktree_inventory`) onto herdr 0.9.5 (`pane list`, `workspace create`, `pane send-text` +
//! `pane send-keys Enter`, `pane read`, `pane close`, `pane rename`, `pane process-info`).
//! `agent start --cwd` is gone on 0.9.5 (`unknown option: --cwd`). There is one start path.
//!
//! A pane is typed into only when `pane process-info` proves the foreground program is an idle
//! shell (herdr's own check: `shell_pid`, `foreground_process_group_id`, and a shell-named
//! foreground process). A missing agent name is not that proof. A running program is never typed
//! into. `stop_in_place` leaves the pane: an idle shell stays, a proven foreground program is
//! signalled, and an unproven foreground is refused.
//!
//! The input line (`draft`) is read off the screen `terminal session observe` streams, cursor and all (0.7.3 and 0.9.5).
//!
//! RESTART RECOVERY: herdr restores the layout and not the program. `start` re-finds the seat's
//! label and, once the foreground is a proven shell, sends the launch line into that pane.

use super::{
    as_paste, bracketed, claude_box, claude_box_live, dedupe_panes, failed, line_file, orca, run_capped, shlex_quote, sleep_short,
    state_root_word, stderr_or, which, Draft, DraftState, HostError, Pane, PaneHost, Settings, Slots, Start, Stopped,
    SUBMIT_TAIL_LINES, TYPED_LINE_MAX,
};
use fleetd_infra::crypto::base64_decode;
use serde_json::Value;

/// More rows than any pane has on screen.
const BLANK_ROWS_MAX: usize = 1000;

/// The columns and rows a look at the screen asks for, more than a pane has: herdr cuts the screen to them, and names no
/// cursor that stands past the cut. The look resizes no pane.
const LOOK: [&str; 2] = ["500", "300"];

/// `observe` runs until it is ended, so the first line it says ends it. [`run_capped`] starts the shell as the leader of a
/// group of its own, and that group is all the signal reaches.
const FIRST_LINE: &str = r#""$@" | { head -n 1; kill -s KILL 0; }"#;

/// The `herdr` pane-host adapter. Executable and call timeout come from settings.
pub struct Herdr {
    exe: String,
    host_timeout_s: f64,
    /// Where a start line too long to type is kept ([`line_file`]).
    state_root: Option<std::path::PathBuf>,
}

impl Herdr {
    /// Build the adapter from settings (`seats.herdr_exe`, `seats.host_timeout_s`).
    pub fn new(settings: &dyn Settings) -> Result<Self, HostError> {
        let exe = match settings.get("seats.herdr_exe") {
            Ok(Value::String(s)) if !s.trim().is_empty() => s,
            Ok(other) => {
                return Err(HostError::Unreadable(format!(
                    "setting seats.herdr_exe is not a non-empty string (got {other})"
                )));
            }
            Err(_) => "herdr".to_owned(),
        };
        Ok(Self {
            exe,
            host_timeout_s: settings.number("seats.host_timeout_s")?,
            state_root: state_root_word(settings, |key| std::env::var(key).ok()).map(Into::into),
        })
    }

    fn cap(&self, timeout: Option<f64>) -> f64 {
        match timeout {
            None => self.host_timeout_s,
            Some(t) => t.max(0.0).min(self.host_timeout_s),
        }
    }

    fn seat_name(start: &Start) -> Result<&str, HostError> {
        let name = if !start.seat.trim().is_empty() {
            start.seat.trim()
        } else {
            start.title.trim()
        };
        if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(HostError::refused(
                "herdr: the start names no valid seat or title",
            ));
        }
        Ok(name)
    }

    /// `command` behind a `cd` into the seat's folder when the pane stands elsewhere.
    fn in_cwd(command: String, start: &Start, pane_cwd: Option<&str>) -> String {
        let same = pane_cwd.is_some_and(|c| c.trim_end_matches('/') == start.cwd.trim_end_matches('/'));
        if same || start.cwd.trim().is_empty() {
            command
        } else {
            format!("cd {} && {command}", shlex_quote(&start.cwd))
        }
    }

    fn extract_error(stdout: &str, stderr: &str, label: &str, rc: i32) -> Option<HostError> {
        for raw in [stderr.trim(), stdout.trim()] {
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
                continue;
            };
            let err_obj = obj
                .get("error")
                .and_then(Value::as_object)
                .or_else(|| (rc != 0 && obj.contains_key("message")).then_some(&obj));
            if let Some(err) = err_obj {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if rc != 0 {
                            failed(rc, &stderr_or(stdout, stderr))
                        } else {
                            "error reply".to_owned()
                        }
                    });
                return Some(match err.get("code").and_then(Value::as_str) {
                    Some(code) if !code.is_empty() => HostError::coded(format!("{label}: {msg}"), code),
                    _ => HostError::refused(format!("{label}: {msg}")),
                });
            }
        }
        None
    }

    fn run_raw(&self, args: &[&str], timeout: Option<f64>) -> Result<(String, String), HostError> {
        let label = format!("herdr {}", args.iter().take(2).copied().collect::<Vec<_>>().join(" "));
        let mut cmd = std::process::Command::new(&self.exe);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = run_capped(&mut cmd, self.cap(timeout))
            .map_err(|why| HostError::unreadable(format!("{label}: {why}")))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let rc = output.status.code().unwrap_or(-1);
        if let Some(err) = Self::extract_error(&stdout, &stderr, &label, rc) {
            return Err(err);
        }
        if rc != 0 {
            return Err(HostError::unreadable(format!(
                "{label}: {}",
                failed(rc, &stderr_or(&stdout, &stderr))
            )));
        }
        Ok((stdout, stderr))
    }

    fn call_json(&self, args: &[&str], timeout: Option<f64>) -> Result<Value, HostError> {
        let label = format!("herdr {}", args.iter().take(2).copied().collect::<Vec<_>>().join(" "));
        let (stdout, _) = self.run_raw(args, timeout)?;
        match serde_json::from_str::<Value>(stdout.trim()) {
            Ok(Value::Object(mut obj)) => Ok(obj
                .remove("result")
                .filter(Value::is_object)
                .unwrap_or_else(|| Value::Object(Default::default()))),
            _ => Err(HostError::unreadable(format!("{label}: unparseable JSON reply"))),
        }
    }

    fn call_ok(&self, args: &[&str], timeout: Option<f64>) -> Result<(), HostError> {
        self.run_raw(args, timeout).map(|_| ())
    }

    fn call_text(&self, args: &[&str], timeout: Option<f64>) -> Result<String, HostError> {
        self.run_raw(args, timeout).map(|(stdout, _)| stdout)
    }

    /// What stands in the pane's input line, from one look at its screen. A look that brings no screen is `Err`, and a screen
    /// that shows no input line [`DraftState::Unknown`]: neither is ever an empty line.
    fn draft_read(&self, handle: &str) -> Draft {
        let label = "herdr terminal session observe";
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", FIRST_LINE, "sh", &self.exe, "terminal", "session", "observe", handle, "--cols", LOOK[0], "--rows", LOOK[1]]);
        let out = run_capped(&mut cmd, self.host_timeout_s).map_err(|why| HostError::unreadable(format!("{label}: {why}")))?;
        let (said, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let frame = serde_json::from_str::<Value>(said.trim()).unwrap_or(Value::Null);
        match Screen::of(&frame) {
            Some(screen) => Ok(screen.input_line()),
            None => {
                // A pane that is gone is one line too: `terminal.closed` with its reason.
                let why = frame.get("reason").and_then(Value::as_str).unwrap_or(stderr.trim());
                Err(HostError::unreadable(format!("{label}: no screen came{}{}", if why.is_empty() { "" } else { ": " }, why)))
            }
        }
    }

    fn pane_named(&self, name: &str) -> Result<Option<Pane>, HostError> {
        let panes = self.list(None)?;
        let matches: Vec<Pane> = panes
            .into_iter()
            .filter(|p| p.title.as_deref() == Some(name))
            .collect();
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.into_iter().next()),
            _ => Err(HostError::refused(format!(
                "herdr: multiple panes named {name:?}; refusing to guess"
            ))),
        }
    }

    /// `text` as it is, then its Enter.
    fn keys(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
        if !text.is_empty() {
            self.call_ok(&["pane", "send-text", handle, text], None)?;
        }
        if enter {
            self.call_ok(&["pane", "send-keys", handle, "Enter"], None)?;
        }
        Ok(())
    }

    /// Herdr 0.9.5 `pane process-info`. Typing requires an idle shell. A program pid is returned
    /// only so `stop_in_place` can end that program and leave the pane.
    fn foreground(&self, pane_id: &str) -> Result<Foreground, HostError> {
        let reply = self.call_json(&["pane", "process-info", "--pane", pane_id], None)?;
        let info = reply
            .get("process_info")
            .filter(|v| v.is_object())
            .unwrap_or(&reply);
        if info.get("pane_id").is_some_and(|id| id.as_str() != Some(pane_id)) {
            return Err(HostError::refused(format!("herdr: process-info did not name pane {pane_id}")));
        }
        let Some(shell_pid) = info.get("shell_pid").and_then(Value::as_u64).filter(|pid| *pid > 0) else {
            return Err(HostError::refused(format!(
                "herdr: pane {pane_id} process-info names no shell_pid, so the foreground is unproven and nothing is typed"
            )));
        };
        let processes = info.get("foreground_processes").and_then(Value::as_array);
        let fg_pgid = info.get("foreground_process_group_id").and_then(Value::as_u64);
        let (Some(processes), Some(fg_pgid)) = (processes, fg_pgid) else {
            return foreground_from_proc(pane_id, shell_pid);
        };
        let idle_shell = fg_pgid == shell_pid
            && processes.iter().any(|process| {
                process.get("pid").and_then(Value::as_u64) == Some(shell_pid) && process_is_shell(process)
            });
        let program_pids: Vec<u64> = processes
            .iter()
            .filter_map(|process| process.get("pid").and_then(Value::as_u64))
            .filter(|pid| *pid != shell_pid)
            .collect();
        if !idle_shell && program_pids.is_empty() {
            return Err(HostError::refused(format!(
                "herdr: pane {pane_id} foreground is not a proven shell and names no program pid, so nothing is typed"
            )));
        }
        Ok(Foreground {
            idle_shell,
            program_pids,
            identity: info.get("pane_id").map(|_| (shell_pid, fg_pgid)),
        })
    }

    fn stop_foreground(&self, handle: &str, within_s: f64, check: impl Fn(&Foreground) -> Result<(), HostError>) -> Result<Stopped, HostError> {
        if !self.list(None)?.iter().any(|r| r.handle == handle) {
            return Err(HostError::not_found(format!("herdr stop_in_place: no pane {handle}")));
        }
        // Ctrl-C goes to the foreground group, not to a pid on the host. Some programs
        // take two. Re-prove the foreground *after* each wait, before sending another.
        let deadline = crate::record::now_epoch() + within_s.max(2.0).min(self.host_timeout_s.max(2.0));
        let mut fg = self.foreground(handle)?;
        let original = fg.identity;
        while !fg.idle_shell {
            if fg.identity != original || fg.program_pids.is_empty() {
                return Err(HostError::refused(format!("herdr stop_in_place: pane {handle} foreground changed or is unproven")));
            }
            check(&fg)?;
            if crate::record::now_epoch() >= deadline {
                return Err(HostError::refused(format!("herdr stop_in_place: pane {handle} still has a foreground program after Ctrl-C")));
            }
            self.call_ok(&["pane", "send-keys", handle, "C-c"], None)?;
            sleep_short((deadline - crate::record::now_epoch()).clamp(0.0, 1.0));
            fg = self.foreground(handle)?;
        }
        Ok(Stopped::InPlace)
    }

    fn type_launch(&self, pane: &Pane, start: &Start) -> Result<String, HostError> {
        let fg = self.foreground(&pane.handle)?;
        if !fg.idle_shell {
            return Err(HostError::refused(format!(
                "herdr: pane {} foreground is not a proven shell, refusing to type a launch line into it",
                pane.handle
            )));
        }
        // Start::line uses `exec env`. Run it in a child so the pane's session leader
        // remains a shell, ready for the next launch when the foreground program ends.
        let mut cmd = Self::in_cwd(format!("/bin/sh -c {}", shlex_quote(&start.line)), start, pane.cwd.as_deref());
        let mut kept = None;
        if cmd.len() > TYPED_LINE_MAX {
            let file = line_file(self.state_root.as_deref(), &start.line)?;
            cmd = Self::in_cwd(format!("/bin/sh {}", shlex_quote(&file.to_string_lossy())), start, pane.cwd.as_deref());
            kept = Some(file);
        }
        // Into the shell that was just proven, so by keys.
        if let Err(e) = self.keys(&pane.handle, &cmd, true) {
            if let Some(file) = kept {
                let _ = std::fs::remove_file(file);
            }
            return Err(e);
        }
        Ok(pane.handle.clone())
    }
}

/// Stands behind each letter that is drawn faint in a [`Screen`]'s rows; no frame brings one of its own (`Screen::of`).
const FAINT: char = '\u{2}';

/// Whether the SGR `words` leave the text faint, from `faint` before them. The numbers of a colour (`38;2;R;G;B`, `48;5;N`)
/// are none of them a 2 or a 0 of its own.
fn faint_after(words: &str, faint: bool) -> bool {
    let (mut words, mut faint) = (words.split(';'), faint);
    while let Some(word) = words.next() {
        match word {
            "" | "0" | "22" => faint = false,
            "2" => faint = true,
            "38" | "48" | "58" => {
                let colour = match words.next() { Some("2") => 3, Some("5") => 1, _ => 0 };
                words.by_ref().take(colour).for_each(drop);
            }
            _ => {}
        }
    }
    faint
}

/// One `terminal.frame` of `observe`: the rows as drawn, and the cursor.
struct Screen {
    /// With a [`FAINT`] behind each faint letter; a frame's own lines and blanks carry none.
    rows: Vec<String>,
    /// Row and column from 0.
    cursor: (usize, usize),
    shown: bool,
    width: usize,
}

impl Screen {
    /// `None` for any line that is not a whole frame, or whose cursor stands outside it.
    fn of(frame: &Value) -> Option<Self> {
        if frame.get("type")?.as_str()? != "terminal.frame" || !frame.get("full")?.as_bool()? {
            return None;
        }
        let size = |key: &str| frame.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
        let (width, height) = (size("width")?, size("height")?);
        let drawn = String::from_utf8(base64_decode(frame.get("bytes")?.as_str()?)?).ok()?;
        let mut rows = vec![String::new(); height];
        let (mut at, mut shown, mut faint) = ((0, 0), None, false);
        let mut chars = drawn.chars();
        while let Some(c) = chars.next() {
            if c != '\u{1b}' {
                // herdr writes every cell of a row in turn, the blank ones too, so a row is what is written on it.
                if !c.is_control() {
                    let row = rows.get_mut(at.0)?;
                    row.push(c);
                    if faint && !c.is_whitespace() && !('\u{2500}'..='\u{259f}').contains(&c) { row.push(FAINT); }
                }
                continue;
            }
            match chars.next()? {
                '[' => {
                    let mut words = String::new();
                    let verb = loop {
                        let c = chars.next()?;
                        if ('@'..='~').contains(&c) { break c; }
                        words.push(c);
                    };
                    match (verb, words.as_str()) {
                        ('H', _) => {
                            let (row, col) = words.split_once(';')?;
                            at = (row.parse::<usize>().ok()?.checked_sub(1)?, col.parse::<usize>().ok()?.checked_sub(1)?);
                        }
                        ('m', _) => faint = faint_after(&words, faint),
                        ('h' | 'l', "?25") => shown = Some(verb == 'h'),
                        _ => {}
                    }
                }
                ']' => while !matches!(chars.next()?, '\u{7}' | '\\') {},
                _ => {}
            }
        }
        rows.iter_mut().for_each(|row| row.truncate(row.trim_end().len()));
        (at.0 < height && at.1 < width).then_some(Self { rows, cursor: at, shown: shown?, width })
    }

    /// The text typed in the box `reader` finds on `rows`. What stands faint in it is the program's hint, not a person's
    /// words, so a box that holds a hint alone is empty. Only the faint letters of that same box are left out: a reader that
    /// does not find the box with the letters marked leaves its text whole.
    fn typed(rows: &[String], reader: impl Fn(&str) -> Option<String>) -> Option<String> {
        let marked = rows.join("\n");
        let whole = reader(&marked.replace(FAINT, ""))?;
        let Some(held) = reader(&marked).filter(|held| held.replace(FAINT, "") == whole) else { return Some(whole) };
        let mut typed = String::new();
        for c in held.chars() {
            if c == FAINT { typed.pop(); } else { typed.push(c); }
        }
        Some(typed.trim().to_owned())
    }

    /// The text of the input box the screen draws, else of the row under the cursor, as tmux's read answers it. A box is a
    /// shell's leftover when the cursor shows below the whole of it: pi ends and leaves its empty box on the screen, and what
    /// a person then types at the shell stands under it.
    fn input_line(&self) -> (String, DraftState) {
        let unknown = (String::new(), DraftState::Unknown);
        // A pane scrolled back, or cut by the frame, has no cursor: herdr hides it in the last cell.
        if !self.shown && self.cursor == (self.rows.len() - 1, self.width - 1) {
            return unknown;
        }
        let above = &self.rows[..self.cursor.0];
        let claude = |screen: &str| claude_box_live(screen).then(|| claude_box(screen).unwrap_or_default().trim().to_owned());
        for (held, ended) in [
            (Self::typed(&self.rows, claude), Self::typed(above, claude_box).is_some()),
            (Self::typed(&self.rows, orca::screen_box), Self::typed(above, orca::screen_box).is_some()),
        ] {
            match held {
                Some(held) if !(self.shown && ended) => return (held, DraftState::String),
                _ => {}
            }
        }
        match self.rows[self.cursor.0].replace(FAINT, "") {
            row if self.shown && !row.is_empty() => (row, DraftState::String),
            _ => unknown,
        }
    }
}

struct Foreground {
    idle_shell: bool,
    program_pids: Vec<u64>,
    /// (session leader, foreground group) from a reply naming this exact pane.
    identity: Option<(u64, u64)>,
}

impl Foreground {
    fn owned_leader(&self, handle: &str, owns: &dyn Fn(i32, i32) -> bool) -> Result<i64, HostError> {
        let unproven = || HostError::refused(format!("herdr: pane {handle} has no proven foreground seat process in its session"));
        let (shell, group) = self.identity.ok_or_else(unproven)?;
        let session = i32::try_from(shell).map_err(|_| unproven())?;
        if self.idle_shell || group == 0 || group == shell || !self.program_pids.iter()
            .any(|&pid| i32::try_from(pid).is_ok_and(|pid| owns(pid, session)))
        {
            return Err(unproven());
        }
        Ok(i64::from(session))
    }
}

fn basename_shell(raw: &str) -> bool {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let base = base.strip_prefix('-').unwrap_or(base);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    matches!(
        base,
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "fish"
            | "ksh"
            | "mksh"
            | "ash"
            | "csh"
            | "tcsh"
            | "elvish"
            | "nu"
            | "xonsh"
            | "pwsh"
    )
}

fn process_is_shell(process: &Value) -> bool {
    process
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(basename_shell)
        || process
            .get("argv")
            .and_then(Value::as_array)
            .and_then(|argv| argv.first())
            .and_then(Value::as_str)
            .is_some_and(basename_shell)
}

/// Herdr named a `shell_pid` and no foreground list. `/proc/<pid>/comm` and the process group
/// (field after `comm` in `/proc/<pid>/stat`, or `PROC_PIDTBSDINFO` on macOS) are the same facts Orca binds a pane by.
fn foreground_from_proc(pane_id: &str, shell_pid: u64) -> Result<Foreground, HostError> {
    #[cfg(target_os = "macos")]
    let (comm, pgrp) = {
        let info = u32::try_from(shell_pid)
            .ok()
            .and_then(|pid| fleetd_infra::proc::macos_bsdinfo(pid).ok().flatten())
            .ok_or_else(|| {
                HostError::refused(format!(
                    "herdr: pane {pane_id} process-info has shell_pid {shell_pid} but no foreground list, and PROC_PIDTBSDINFO cannot be read"
                ))
            })?;
        (info.comm, u64::from(info.pgid))
    };
    #[cfg(not(target_os = "macos"))]
    let (comm, pgrp) = {
        // fail-open-allow: an unreadable /proc comm refuses the pane; herdr named no foreground
        let comm = std::fs::read_to_string(format!("/proc/{shell_pid}/comm")).map_err(|_| {
            HostError::refused(format!(
                "herdr: pane {pane_id} process-info has shell_pid {shell_pid} but no foreground list, and /proc/{shell_pid}/comm cannot be read"
            ))
        })?;
        let pgrp = pgrp_of(shell_pid).ok_or_else(|| {
            HostError::refused(format!(
                "herdr: pane {pane_id} process-info has shell_pid {shell_pid} but /proc/{shell_pid}/stat has no process group"
            ))
        })?;
        (comm, pgrp)
    };
    if basename_shell(comm.trim()) && pgrp == shell_pid {
        Ok(Foreground {
            idle_shell: true,
            program_pids: Vec::new(),
            identity: None,
        })
    } else {
        Err(HostError::refused(format!(
            "herdr: pane {pane_id} foreground is not a proven shell (comm {comm:?}, pgrp {pgrp})"
        )))
    }
}

#[cfg(not(target_os = "macos"))]
fn pgrp_of(pid: u64) -> Option<u64> {
    // fail-open-allow: an unreadable /proc stat is no process group, and the caller refuses the pane
    let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let end = raw.iter().rposition(|b| *b == b')')?;
    let rest = std::str::from_utf8(raw.get(end + 1..)?).ok()?;
    let mut parts = rest.split_whitespace();
    let _state = parts.next()?;
    let _ppid = parts.next()?;
    parts.next()?.parse().ok()
}


fn non_empty_str(row: &Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl PaneHost for Herdr {
    fn name(&self) -> &str {
        "herdr"
    }

    fn present(&self) -> bool {
        which(&self.exe).is_some()
    }

    fn list(&self, timeout: Option<f64>) -> Result<Vec<Pane>, HostError> {
        let reply = self.call_json(&["pane", "list"], timeout)?;
        let panes = reply.get("panes").and_then(Value::as_array).ok_or_else(|| {
            HostError::unreadable("herdr pane list did not return a panes array")
        })?;
        let mut rows = Vec::with_capacity(panes.len());
        for row in panes {
            if !row.is_object() {
                return Err(HostError::unreadable(
                    "herdr pane list has a row that is not an object",
                ));
            }
            let handle = non_empty_str(row, "pane_id").ok_or_else(|| {
                HostError::unreadable("herdr pane list has a row with no pane_id")
            })?;
            let title = non_empty_str(row, "label")
                .or_else(|| non_empty_str(row, "name"))
                .or_else(|| non_empty_str(row, "title"));
            let cwd = non_empty_str(row, "foreground_cwd").or_else(|| non_empty_str(row, "cwd"));
            let agent = non_empty_str(row, "agent").or_else(|| non_empty_str(row, "display_agent"));
            // A missing agent name is not a shell. `pane process-info` decides that before a type.
            let pty = non_empty_str(row, "terminal_id");
            rows.push(Pane {
                handle,
                title,
                cwd,
                alive: true,
                pty,
                shell: false,
                agent,
                ..Pane::default()
            });
        }
        dedupe_panes(rows)
    }

    fn custody_leader(&self, pane: &Pane, owns: &dyn Fn(i32, i32) -> bool) -> Result<Option<i64>, HostError> {
        // `pane list` has no leader. Probe only the candidate, not every pane in the workspace.
        self.foreground(&pane.handle)?.owned_leader(&pane.handle, owns).map(Some)
    }

    fn start(&self, start: &Start) -> Result<String, HostError> {
        let name = Self::seat_name(start)?;
        if start.line.trim().is_empty() {
            return Err(HostError::refused(
                "herdr: the start names no command, so nothing was started",
            ));
        }
        if let Some(existing) = self.pane_named(name)? {
            return self.type_launch(&existing, start);
        }
        if start.cwd.trim().is_empty() {
            return Err(HostError::refused("herdr workspace create: empty cwd"));
        }
        let made = self.call_json(
            &[
                "workspace",
                "create",
                "--cwd",
                &start.cwd,
                "--label",
                name,
                "--no-focus",
            ],
            None,
        )?;
        let pane_id = made
            .pointer("/root_pane/pane_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                HostError::coded(
                    "herdr workspace create: reply has no root_pane.pane_id",
                    "missing pane_id in reply",
                )
            })?;
        // 0.9.5 puts --label on the workspace. pane list reads the pane's own label,
        // so a restart can miss the seat and open a second workspace. Rename the pane.
        if let Err(err) = self.title(&pane_id, name) {
            let _ = self.stop(&pane_id);
            return Err(err);
        }
        let fresh = Pane {
            handle: pane_id.clone(),
            title: Some(name.to_owned()),
            cwd: Some(start.cwd.clone()),
            alive: true,
            ..Pane::default()
        };
        match self.type_launch(&fresh, start) {
            Ok(id) => Ok(id),
            Err(err) => {
                let _ = self.stop(&pane_id);
                Err(err)
            }
        }
    }

    fn tail(&self, handle: &str, lines: usize) -> Result<String, HostError> {
        // `--lines` counts the blank rows under the cursor, so ask past them for as many rows as no pane is tall; the
        // trim below then keeps the last `lines` of text, as tmux's tail does.
        let depth = lines.saturating_add(BLANK_ROWS_MAX).to_string();
        let shown = self.call_text(
            &["pane", "read", handle, "--source", "recent", "--lines", &depth],
            None,
        )?;
        if lines == 0 {
            return Ok(String::new());
        }
        let mut kept: Vec<&str> = shown.split('\n').collect();
        while kept.last().is_some_and(|l| l.trim().is_empty()) {
            kept.pop();
        }
        let take = kept.len().saturating_sub(lines);
        Ok(kept[take..].join("\n"))
    }

    fn tail_held(&self, handle: &str, lines: usize) -> Result<String, HostError> {
        // `pane read` is one local socket call, so a look that types nothing reads now.
        self.tail(handle, lines)
    }

    fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
        if as_paste(self, handle, text, enter)? {
            return self.keys(handle, &bracketed(text), enter);
        }
        self.keys(handle, text, enter)
    }

    fn pastes(&self, handle: &str) -> Result<bool, HostError> {
        let reply = self.call_json(&["pane", "get", handle], None)?;
        let pane = reply.get("pane").ok_or_else(|| HostError::unreadable(format!("herdr pane get did not name pane {handle}")))?;
        Ok(non_empty_str(pane, "agent").as_deref() == Some("opencode") || orca::opencode_box(&self.tail(handle, SUBMIT_TAIL_LINES)?))
    }

    fn stop(&self, handle: &str) -> Result<(), HostError> {
        self.call_json(&["pane", "close", handle], None).map(|_| ())
    }

    fn stop_in_place(&self, handle: &str, within_s: f64) -> Result<Stopped, HostError> {
        self.stop_foreground(handle, within_s, |_| Ok(()))
    }

    fn stop_owned(&self, pane: &Pane, within_s: f64, owns: &dyn Fn(i32, i32) -> bool) -> Result<Stopped, HostError> {
        self.stop_foreground(&pane.handle, within_s, |fg| {
            if Some(fg.owned_leader(&pane.handle, owns)?) != pane.leader {
                return Err(HostError::refused(format!("herdr: pane {} changed session before stop", pane.handle)));
            }
            Ok(())
        })
    }

    fn draft(&self, handle: &str) -> Option<Draft> {
        Some(self.draft_read(handle))
    }

    fn reads_composer(&self) -> bool {
        // herdr has no composer field: `draft` reads the screen, as tmux's does.
        false
    }

    fn title(&self, handle: &str, label: &str) -> Result<(), HostError> {
        if label.trim().is_empty() {
            return Err(HostError::refused("herdr pane rename: empty title"));
        }
        self.call_json(&["pane", "rename", handle, label], None)
            .map(|_| ())
    }

    fn replace(&self, handle: &str, start: &Start) -> Result<String, HostError> {
        let name = Self::seat_name(start)?;
        let before = self.list(None)?;
        let prior = before
            .iter()
            .find(|row| row.handle == handle || row.title.as_deref() == Some(name))
            .cloned();
        if let Some(prior) = prior {
            return self.type_launch(&prior, start);
        }
        self.start(start)
    }

    fn worktree_inventory(&self) -> Result<Vec<(String, Option<String>)>, HostError> {
        Ok(self
            .list(None)?
            .into_iter()
            .map(|row| (row.handle, row.cwd))
            .collect())
    }
}

/// The `herdr` adapter's CLI slots for hook rungs (`host::slots`).
pub fn slots() -> Slots {
    let mut slots = Slots::default();
    slots.programs.push("herdr");
    slots.sends.insert(
        "herdr",
        vec![
            vec!["pane", "send-text"],
            vec!["pane", "send-keys"],
            vec!["pane", "run"],
            vec!["agent", "prompt"],
            vec!["agent", "send-keys"],
            // Up to 0.7.3; `agent prompt` took its place.
            vec!["agent", "send"],
        ],
    );
    // No flag names the pane or the text: both are plain words ([`pane_and_text`]).
    slots.targets.insert("herdr", vec![]);
    slots.texts.insert("herdr", vec![]);
    // `pane run` and `agent prompt` press Enter themselves.
    slots.submits.insert("herdr", vec!["Enter", "enter", "run", "prompt"]);
    slots
}

/// Where a send names its pane and its text, as places in `words` (the send's verb first, as [`slots`] spells it):
/// `PANE TEXT`, past the flags that stand before them. `agent prompt` reads its own flags after the pane too; every
/// other send types what follows the pane as it stands. Keys are no text.
pub fn pane_and_text(words: &[&str]) -> (Option<usize>, Vec<usize>) {
    const VALUED: [&str; 5] = ["--session", "--machine", "--remote", "--until", "--timeout"];
    let verb = words.get(1).copied().unwrap_or("");
    let (mut pane, mut text, mut i) = (None, Vec::new(), 2);
    while i < words.len() {
        let word = words[i];
        if word.starts_with("--") && (pane.is_none() || verb == "prompt") {
            i += if VALUED.contains(&word) { 2 } else { 1 };
            continue;
        }
        if pane.is_none() {
            pane = Some(i);
        } else if verb != "send-keys" {
            text.push(i);
        }
        i += 1;
    }
    (pane, text)
}
