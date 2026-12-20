//! `fleet watch`: one command a person runs around their own command, or a share of a pane they already have, so a
//! chosen seat is told in chat when it ERRORS, STALLS or FINISHES, and can read the whole output live from the log
//! each row names.
//!
//! Two halves, as `fleet interview` (fleetd-actuators interview.rs) is built:
//! - [`answer`] is duty 2's `cli.run` verb (SeatsDuty, ledger/duty2.jsonl `invocation:routes:fleet watch`): help, and
//!   every refusal (no command, an unknown word, no seat to tell) answered with nothing run; otherwise an `exec` of
//!   `<this fleetd> watch --global <dir> --events-fd 3 ARGS` and, beside it, the ONE seat to tell. The kept client
//!   (go/kept-client/660-watch.patch, current_watch.go) starts that program as its child on the caller's terminal, with a
//!   pipe as descriptor 3, so the command runs with the caller's terminal and its exit code is the verb's. The resident
//!   runs nothing.
//! - [`cli`] is `fleetd watch`, that process. A command runs under util-linux `script` (which keeps the person's
//!   terminal a terminal for the command and writes the log; a fixed program, never a configured one, as it holds the
//!   terminal) when stdin and stdout are a terminal and `watch.pty` is on, else on pipes this process copies byte for byte to its own stdout and stderr and to the log. Either way
//!   the log's growth is the one output clock the stall reads. A pane is read through the pane host in effect
//!   ([`crate::host::detect_for`]: tmux's capture-pane, Orca's terminal read), never a second reader.
//!
//! This process tells nobody itself and runs no poster. Each event is one JSON line on the event channel,
//! `{kind, summary, excerpt, log}` (kind ERROR, STALL, FINISHED or ENDED, the excerpt bounded by `watch.post_lines` and
//! `watch.post_bytes_max`), and names no recipient: the kept client that started it, the process that already proves who
//! the caller is, fixed the seat at start, words the row as a watched command's automated output and signs it with its own
//! key. No key reaches this process (the client drops the owner key it took from the environment it hands on) and the
//! channel is close-on-exec here, so the watched command never sees it. `--dry-run` says each event on stderr instead.
//! Every bound is a setting (`watch.*` in the shipped catalog). An event never blocks the output copy and never changes
//! the exit code.

use super::settings::{shipped_bounds, DutyHostSettings};
use crate::host::{self, Settings as _};
use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The verb's usage, its help answer.
pub const USAGE: &str = "usage: fleet watch [--to SEAT] [--stall S] [--dry-run] -- COMMAND [ARGS...]
       fleet watch --pane HANDLE [--host NAME] [--to SEAT] [--stall S] [--dry-run]
Runs COMMAND in this terminal as you typed it (its exit code is this verb's) and tells SEAT in chat when it ERRORS
(exits non-zero), STALLS (prints nothing for watch.stall_s seconds: once per quiet spell, at most watch.stall_posts_max
a run) or FINISHES (exits 0). Each row names the log under watch.log_dir that holds the whole output, so SEAT can read
it live (tail -f); a row quotes at most watch.post_lines lines and watch.post_bytes_max bytes of it.
--pane watches a pane you already have, read through the pane host (HANDLE: a tmux session name or an Orca terminal
handle; --host, else FLEET_METAHARNESS, else seats.pane_host names the host): STALL when its screen has not moved for
watch.stall_s seconds, ENDED when it goes away. A pane gives no exit code, so a pane share never says ERROR.
SEAT defaults to watch.default_seat; --stall S stands in for watch.stall_s for this watch, within that setting's bounds.
--dry-run says each row on stderr and sends none.";

/// The kept client's environment word that names the pane host in effect ([`host::METAHARNESS_ENV`]).
const HOST_ENV: &str = host::METAHARNESS_ENV;

/// The descriptor the kept client passes as the event channel (current_watch.go: the child's first extra file).
const EVENTS_FD: &str = "3";

/// Fixed: a program that holds the caller's terminal is never a setting.
const PTY_PROGRAM: &str = "script";

/// What a row may carry beyond its excerpt (`watch.post_bytes_max`): the client's lead, the kind, the summary and the
/// log path (each clipped at 400 bytes by the client) and the fence around them.
const ROW_OVERHEAD: usize = 1024;

/// What the words ask, read the same way by the verb and by the process it execs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Ask {
    to: Option<String>,
    stall: Option<String>,
    dry_run: bool,
    pane: Option<String>,
    host: Option<String>,
    command: Vec<String>,
}

fn parse(args: &[String]) -> Result<Ask, String> {
    let mut ask = Ask::default();
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        match word {
            "--" => {
                ask.command = args[i + 1..].to_vec();
                break;
            }
            "--dry-run" => ask.dry_run = true,
            "--to" | "--pane" | "--host" | "--stall" => {
                let value = args.get(i + 1).filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| format!("fleet watch: {word} takes a value"))?;
                let slot = match word {
                    "--to" => &mut ask.to,
                    "--pane" => &mut ask.pane,
                    "--stall" => &mut ask.stall,
                    _ => &mut ask.host,
                };
                if slot.replace(value.clone()).is_some() {
                    return Err(format!("fleet watch: {word} is given twice"));
                }
                i += 1;
            }
            other => {
                return Err(format!("fleet watch: {other:?} is not a word of this verb (the command to run goes after --)\n{USAGE}"))
            }
        }
        i += 1;
    }
    match (&ask.pane, ask.command.is_empty()) {
        (Some(_), false) => Err("fleet watch: --pane watches a pane you have; a COMMAND after -- is the other form, not both".into()),
        (None, true) => Err(format!("fleet watch: name a COMMAND after -- or a --pane to watch; nothing ran\n{USAGE}")),
        (None, false) if ask.host.is_some() => Err("fleet watch: --host names the pane host of a --pane watch".into()),
        _ => Ok(ask),
    }
}

/// The `watch.*` settings, read once.
struct Knobs {
    default_seat: String,
    stall_s: f64,
    poll_s: f64,
    post_lines: usize,
    post_bytes_max: usize,
    stall_posts_max: u32,
    pty: bool,
    log_dir: PathBuf,
    retention_days: f64,
}

impl Knobs {
    fn read(global: &Path) -> Result<Knobs, String> {
        let s = DutyHostSettings { global, state_root: global };
        let named = |key: &str, e: host::HostError| format!("fleet watch: setting {key} does not read: {e}");
        let number = |key: &str| s.number(key).map_err(|e| named(key, e));
        let count = |key: &str| s.count(key).map_err(|e| named(key, e)).map(|n| n.max(0) as u64);
        let text = |key: &str| s.text(key).map_err(|e| named(key, e));
        Ok(Knobs {
            default_seat: text("watch.default_seat")?.trim().to_owned(),
            stall_s: number("watch.stall_s")?,
            poll_s: number("watch.poll_s")?,
            post_lines: count("watch.post_lines")? as usize,
            post_bytes_max: count("watch.post_bytes_max")? as usize,
            stall_posts_max: count("watch.stall_posts_max")?.min(u64::from(u32::MAX)) as u32,
            pty: s.flag("watch.pty").map_err(|e| named("watch.pty", e))?,
            log_dir: expand(&text("watch.log_dir")?, global),
            retention_days: number("watch.retention_days")?,
        })
    }
}

/// `{global}` the fleet global dir, a leading `~` the home, a relative path under the global dir.
fn expand(raw: &str, global: &Path) -> PathBuf {
    let text = raw.replace("{global}", &global.to_string_lossy());
    let path = match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
        _ => PathBuf::from(text),
    };
    if path.is_absolute() { path } else { global.join(path) }
}

/// A watch the words and the settings allow: what to run or read, and whom to tell.
struct Plan {
    ask: Ask,
    seat: String,
    knobs: Knobs,
}

fn plan(global: &Path, args: &[String]) -> Result<Plan, String> {
    let ask = parse(args)?;
    let mut knobs = Knobs::read(global)?;
    if let Some(word) = &ask.stall {
        let (min, max) = shipped_bounds("watch.stall_s");
        let (lo, hi) = (min.unwrap_or(0.0), max.unwrap_or(f64::MAX));
        knobs.stall_s = word.parse::<f64>().ok().filter(|s| s.is_finite() && (lo..=hi).contains(s)).ok_or_else(|| {
            format!("fleet watch: --stall takes seconds from {lo} to {hi} (watch.stall_s's bounds), not {word:?}; nothing ran")
        })?;
    }
    let seat = ask.to.clone().or_else(|| Some(knobs.default_seat.clone()).filter(|s| !s.is_empty())).ok_or_else(|| {
        "fleet watch: no seat to tell: pass --to SEAT or set watch.default_seat; nothing ran".to_owned()
    })?;
    Ok(Plan { ask, seat, knobs })
}

/// Duty 2's `fleet watch` (`cli.run`): help, a refusal with nothing run, or the exec of this binary's `watch`
/// word in the caller's cwd, with the one seat its rows go to (`watch.to`) and their byte bound beside it.
pub(crate) fn answer(global: &Path, request: &Map<String, Value>, args: &[String]) -> Value {
    if asks_help(args) {
        return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect()).to_value();
    }
    let plan = match plan(global, args) {
        Ok(plan) => plan,
        Err(why) => return CliAnswer::refuse(2, why).to_value(),
    };
    // procfs names a binary replaced while it runs "<path> (deleted)", which no client can start (a land gate relinked
    // the shared target's fleetd under a running front and both watch teeth exited 127); the path itself runs.
    let exe = match super::own_exe().map(|p| fs::canonicalize(&p).unwrap_or(p)) {
        Ok(p) if p.is_file() => p.to_string_lossy().into_owned(),
        Ok(p) => {
            let gone = format!("fleet watch: this fleetd's binary is gone from {} (removed while it runs); nothing ran", p.display());
            return CliAnswer::refuse(1, gone).to_value();
        }
        Err(e) => return CliAnswer::refuse(1, format!("fleet watch: this fleetd's own path does not read: {e}")).to_value(),
    };
    let cwd = request.get("cwd").and_then(Value::as_str).unwrap_or("").to_owned();
    let mut argv = vec![exe, "watch".to_owned(), "--global".to_owned(), global.to_string_lossy().into_owned()];
    argv.extend(["--events-fd".to_owned(), EVENTS_FD.to_owned()]);
    argv.extend(args.iter().cloned());
    json!({
        "lines": [], "notes": [], "rc": 0,
        "exec": {"argv": argv, "env": {}, "cwd": cwd, "unset": []},
        "watch": {"to": plan.seat, "bytes_max": plan.knobs.post_bytes_max + ROW_OVERHEAD},
    })
}

/// `fleetd watch --global DIR [--events-fd N] ARGS`: the watch itself, in the caller's terminal. Its exit code is the
/// command's (128 + the signal that ended it), 2 for words or settings that do not allow a watch, 0 when a watched pane
/// went away.
pub fn cli(args: &[String]) -> i32 {
    let (global, rest) = match args {
        [flag, dir, rest @ ..] if flag == "--global" && !dir.is_empty() => (PathBuf::from(dir), rest),
        _ => {
            eprintln!("fleet watch: run it as `fleet watch`; the front names the fleet home");
            return 2;
        }
    };
    let (fd, rest) = match rest {
        [flag, n, rest @ ..] if flag == "--events-fd" => (Some(n.as_str()), rest),
        _ => (None, rest),
    };
    if asks_help(rest) {
        println!("{USAGE}");
        return 0;
    }
    let plan = match plan(&global, rest) {
        Ok(plan) => plan,
        Err(why) => {
            eprintln!("{why}");
            return 2;
        }
    };
    // The channel is taken (close-on-exec from here) whenever it is passed, a dry run's too, so no command this process
    // starts ever holds it; a dry run then closes it unused, and needs none.
    let channel = match fd.map(|n| (n, n.parse::<i32>().map_err(|e| io::Error::other(e.to_string())).and_then(fleetd_infra::fs::take_inherited_pipe))) {
        Some((n, Err(e))) if !plan.ask.dry_run => {
            eprintln!("fleet watch: the event channel (descriptor {n}) is not usable: {e}; nothing ran");
            return 2;
        }
        Some((_, taken)) => taken.ok().filter(|_| !plan.ask.dry_run),
        None if plan.ask.dry_run => None,
        None => {
            eprintln!("fleet watch: no event channel: run it as `fleet watch` (the client tells the seat), or pass --dry-run; nothing ran");
            return 2;
        }
    };
    let logs = match Logs::open(&plan.knobs) {
        Ok(logs) => logs,
        Err(why) => {
            eprintln!("fleet watch: the log folder {} is not usable: {why}; nothing ran", plan.knobs.log_dir.display());
            return 2;
        }
    };
    // TERM and INT are caught as flags from here: Ctrl-C reaches the command from the terminal itself, and the watch lives
    // on to say how it ended; a TERM sent to the watch is passed to the command. A child starts with the default actions.
    let stops = fleetd_infra::signals::CaughtStops::install();
    let events = Events { channel, seat: plan.seat.clone(), log: logs.log.display().to_string(), journal: logs.journal.clone() };
    match &plan.ask.pane {
        Some(handle) => watch_pane(&plan, &global, handle, &logs, &events, &stops),
        None => watch_command(&plan, &logs, &events, &stops),
    }
}

fn secs(s: f64) -> Duration {
    Duration::try_from_secs_f64(s.max(0.0)).unwrap_or(Duration::from_secs(1))
}

/// One watch's files: the output log (the caller's alone) and the journal of each row and whether it went out.
struct Logs {
    log: PathBuf,
    journal: PathBuf,
}

impl Logs {
    /// Make the folder, drop this verb's files older than `watch.retention_days` (0 keeps every one), and create this watch's.
    fn open(knobs: &Knobs) -> io::Result<Logs> {
        fs::DirBuilder::new().mode(0o700).recursive(true).create(&knobs.log_dir)?;
        if knobs.retention_days > 0.0 {
            let keep = secs(knobs.retention_days * 86_400.0);
            for entry in fs::read_dir(&knobs.log_dir)?.filter_map(Result::ok) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let ours = name.starts_with("watch-") && (name.ends_with(".log") || name.ends_with(".posts.jsonl"));
                let old = entry.metadata().and_then(|m| m.modified()).ok()
                    .and_then(|at| SystemTime::now().duration_since(at).ok()).is_some_and(|age| age > keep);
                if ours && old {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let id = format!("watch-{stamp}-{}", std::process::id());
        let log = knobs.log_dir.join(format!("{id}.log"));
        fleetd_infra::fs::open_no_follow(&log, fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false)?;
        Ok(Logs { journal: knobs.log_dir.join(format!("{id}.posts.jsonl")), log })
    }

    fn len(&self) -> Option<u64> {
        fs::metadata(&self.log).ok().map(|m| m.len())
    }
}

/// The event channel: one JSON line per event, `{kind, summary, excerpt, log}`, to the client that started this
/// process; it names no recipient (the client fixed it at start). Each event is journaled with whether it went.
struct Events {
    channel: Option<fs::File>,
    seat: String,
    log: String,
    journal: PathBuf,
}

impl Events {
    fn post(&self, kind: &str, summary: &str, excerpt: &str) {
        let record = json!({"kind": kind, "summary": summary, "excerpt": excerpt, "log": self.log});
        let sent = match &self.channel {
            None => {
                eprintln!("fleet watch: would tell {} {kind}: {summary} (log {}){}", self.seat, self.log, with_tail(String::new(), excerpt));
                Err("dry run".to_owned())
            }
            Some(channel) => {
                let mut channel: &fs::File = channel;
                channel.write_all(format!("{record}\n").as_bytes()).map_err(|e| e.to_string())
            }
        };
        let row = json!({
            "at": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0),
            "kind": kind, "seat": self.seat, "sent": sent.is_ok(), "why": sent.as_ref().err(), "summary": summary,
        });
        let journaled = fleetd_infra::fs::open_no_follow(&self.journal, fs::OpenOptions::new().append(true).create(true).mode(0o600), false)
            .and_then(|mut file| writeln!(file, "{row}"));
        if let Err(e) = journaled {
            eprintln!("fleet watch: the {kind} event was not journaled in {}: {e}", self.journal.display());
        }
        if let (Err(why), Some(_)) = (&sent, &self.channel) {
            eprintln!("fleet watch: the {kind} event did not reach the client: {why}");
        }
    }
}

/// An exit status as a shell reads it: the code, or 128 + the signal.
fn code_of(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// How long, as a person reads it.
fn took(d: Duration) -> String {
    fleetd_infra::time::age_hm(d.as_secs_f64())
}

fn line_of(command: &[String]) -> String {
    command.iter().map(|w| host::shlex_quote(w)).collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    format!("{}...", text.chars().take(max).collect::<String>())
}

/// Text a person can read from terminal output: escape sequences and control bytes out (tab and newline stay), a line
/// a carriage return rewrote read as its last state, a pty program's own start and done lines dropped.
fn readable(raw: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' || (n == '\u{1b}' && chars.peek() == Some(&'\\')) {
                            if n == '\u{1b}' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\t' | '\r' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.split('\n')
        .map(|line| {
            let line = line.trim_end_matches('\r');
            line.rsplit('\r').next().unwrap_or(line).to_owned()
        })
        .filter(|line| !line.starts_with("Script started on ") && !line.starts_with("Script done on "))
        .collect()
}

/// The last `watch.post_lines` readable lines of `raw`, at most `watch.post_bytes_max` bytes of them.
fn tail_text(raw: &[u8], knobs: &Knobs) -> String {
    let mut lines = readable(raw);
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let start = lines.len().saturating_sub(knobs.post_lines.max(1));
    let mut kept: Vec<String> = lines[start..].to_vec();
    while kept.len() > 1 && kept.iter().map(|l| l.len() + 1).sum::<usize>() > knobs.post_bytes_max {
        kept.remove(0);
    }
    let text = kept.join("\n");
    if text.len() <= knobs.post_bytes_max {
        return text;
    }
    let mut cut = text.len() - knobs.post_bytes_max;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    text[cut..].to_owned()
}

/// The end of the log, read for a row. A log that does not read says so in the row's excerpt, never an empty quote.
fn log_tail(logs: &Logs, knobs: &Knobs) -> String {
    let budget = (knobs.post_bytes_max as u64).saturating_mul(8).clamp(4096, 1 << 20);
    match fleetd_infra::fs::read_no_follow(&logs.log, budget, true) {
        Ok((raw, cut)) => {
            // A cut read starts mid-line: its first, partial line is dropped.
            let start = if cut { raw.iter().position(|&b| b == b'\n').map_or(raw.len(), |i| i + 1) } else { 0 };
            tail_text(&raw[start..], knobs)
        }
        Err(e) => format!("(the log {} did not read: {e})", logs.log.display()),
    }
}

fn with_tail(head: String, tail: &str) -> String {
    if tail.is_empty() { head } else { format!("{head}\n--- last lines ---\n{tail}") }
}

/// The child's output, copied byte for byte to this process's stream and to the log.
fn pump(mut from: impl Read, to: fn() -> Box<dyn Write>, log: Arc<Mutex<fs::File>>, done: mpsc::Sender<()>) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = to();
    let mut out_ok = true;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if out_ok {
            out_ok = out.write_all(&buf[..n]).and_then(|()| out.flush()).is_ok();
        }
        if let Ok(mut log) = log.lock() {
            let _ = log.write_all(&buf[..n]);
        }
    }
    let _ = done.send(());
}

/// A command: started under the pty program when this terminal is one, else on pipes; watched until it exits.
fn watch_command(plan: &Plan, logs: &Logs, events: &Events, stops: &fleetd_infra::signals::CaughtStops) -> i32 {
    let knobs = &plan.knobs;
    let command = &plan.ask.command;
    let line = line_of(command);
    let shown = clip(&line, 200);
    let started = Instant::now();
    let pty = io::stdin().is_terminal() && io::stdout().is_terminal() && knobs.pty;
    let mut pumps = Vec::new();
    let (done_tx, done_rx) = mpsc::channel();
    let spawned = if pty {
        // The quoted command is opaque to script(1)'s argument builder, even if it contains "{log}".
        Command::new(PTY_PROGRAM).args(["-q", "-f", "-e", "-c"]).arg(&line).arg(&logs.log).spawn()
    } else {
        Command::new(&command[0]).args(&command[1..]).stdin(Stdio::inherit()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
    };
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            let rc = if e.kind() == io::ErrorKind::NotFound { 127 } else { 126 };
            let program = if pty { PTY_PROGRAM } else { command[0].as_str() };
            eprintln!("fleet watch: {program}: {e}");
            events.post("ERROR", &format!("`{shown}` could not start ({program}: {e}); exit {rc}"), "");
            return rc;
        }
    };
    if !pty {
        let log = match fleetd_infra::fs::open_no_follow(&logs.log, fs::OpenOptions::new().append(true), false) {
            Ok(file) => Arc::new(Mutex::new(file)),
            Err(e) => {
                eprintln!("fleet watch: the log {} did not open: {e}", logs.log.display());
                let _ = child.kill();
                return code_of(child.wait().unwrap_or_else(|_| ExitStatus::from_raw(1 << 8)));
            }
        };
        if let Some(out) = child.stdout.take() {
            let (log, done) = (Arc::clone(&log), done_tx.clone());
            pumps.push(std::thread::spawn(move || pump(out, || Box::new(io::stdout()), log, done)));
        }
        if let Some(err) = child.stderr.take() {
            let (log, done) = (Arc::clone(&log), done_tx.clone());
            pumps.push(std::thread::spawn(move || pump(err, || Box::new(io::stderr()), log, done)));
        }
    }
    drop(done_tx);
    let pid = child.id() as i32;
    let (exit_tx, exit_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = exit_tx.send(child.wait());
    });
    let poll = secs(knobs.poll_s).max(Duration::from_millis(10));
    let stall = secs(knobs.stall_s);
    let (mut last_len, mut last_growth) = (logs.len().unwrap_or(0), Instant::now());
    let (mut stalled, mut stall_posts, mut termed) = (false, 0u32, false);
    let status = loop {
        match exit_rx.recv_timeout(poll) {
            Ok(status) => break status,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err(io::Error::other("the command's waiter ended")),
        }
        if stops.term() && !termed {
            termed = fleetd_infra::proc::signal_pid(pid, fleetd_infra::proc::SIGTERM);
        }
        let len = logs.len().unwrap_or(last_len);
        if len != last_len {
            (last_len, last_growth, stalled) = (len, Instant::now(), false);
        } else if !stalled && last_growth.elapsed() >= stall {
            stalled = true;
            if stall_posts < knobs.stall_posts_max {
                stall_posts += 1;
                let summary = format!("`{shown}` has printed nothing for {} (running {})", took(last_growth.elapsed()), took(started.elapsed()));
                events.post("STALL", &summary, &log_tail(logs, knobs));
            }
        }
    };
    // A grandchild holding the pipes open (a daemon the command started) never closes them: the copy gets a moment to
    // drain, then the watch ends anyway.
    let drain = Instant::now() + Duration::from_secs(2);
    for _ in &pumps {
        if done_rx.recv_timeout(drain.saturating_duration_since(Instant::now())).is_err() {
            break;
        }
    }
    let rc = match status {
        Ok(status) => code_of(status),
        Err(e) => {
            eprintln!("fleet watch: the command's exit did not read: {e}");
            1
        }
    };
    let ran = took(started.elapsed());
    if rc == 0 {
        events.post("FINISHED", &format!("`{shown}` exited 0 after {ran}"), "");
    } else {
        let how = if rc > 128 { format!("exited {rc} (signal {})", rc - 128) } else { format!("exited {rc}") };
        events.post("ERROR", &format!("`{shown}` {how} after {ran}"), &log_tail(logs, knobs));
    }
    rc
}

/// A pane: its screen read through the pane host each `watch.poll_s`; the latest screen is the log.
fn watch_pane(plan: &Plan, global: &Path, handle: &str, logs: &Logs, events: &Events, stops: &fleetd_infra::signals::CaughtStops) -> i32 {
    let knobs = &plan.knobs;
    let settings = DutyHostSettings { global, state_root: global };
    let word = plan.ask.host.clone().or_else(|| std::env::var(HOST_ENV).ok()).unwrap_or_default();
    let (name, pane_host) = match host::detect_for(&settings, &word) {
        Ok(Some(found)) => found,
        Ok(None) => {
            eprintln!("fleet watch: no pane host is reachable here (--host, {HOST_ENV} or seats.pane_host names it); nothing to watch");
            return 2;
        }
        Err(code) => {
            eprintln!("fleet watch: the pane host did not read ({code}); nothing to watch");
            return 2;
        }
    };
    let lines = knobs.post_lines.max(1);
    let mut screen = match pane_host.tail(handle, lines) {
        Ok(screen) => screen,
        Err(e) => {
            eprintln!("fleet watch: pane {handle} on {name} did not read ({e}); nothing to watch");
            return 2;
        }
    };
    let keep = |screen: &str| {
        let _ = fs::write(&logs.log, screen.as_bytes());
    };
    keep(&screen);
    let started = Instant::now();
    let (poll, stall) = (secs(knobs.poll_s).max(Duration::from_millis(10)), secs(knobs.stall_s));
    let (mut last_change, mut stalled, mut stall_posts) = (Instant::now(), false, 0u32);
    loop {
        std::thread::sleep(poll);
        if stops.int() || stops.term() {
            return 130;
        }
        // One failed read may be a host hiccup: the pane has gone only when a second read, one poll later, fails too.
        let read = pane_host.tail(handle, lines).or_else(|_| {
            std::thread::sleep(poll);
            pane_host.tail(handle, lines)
        });
        match read {
            Err(e) => {
                let summary = format!("pane {handle} ({name}) went away after {} ({e})", took(started.elapsed()));
                events.post("ENDED", &summary, &tail_text(screen.as_bytes(), knobs));
                return 0;
            }
            Ok(now) if now != screen => {
                screen = now;
                keep(&screen);
                (last_change, stalled) = (Instant::now(), false);
            }
            Ok(_) if !stalled && last_change.elapsed() >= stall => {
                stalled = true;
                if stall_posts < knobs.stall_posts_max {
                    stall_posts += 1;
                    let summary = format!("pane {handle} ({name}) has not changed for {} (watched {})", took(last_change.elapsed()), took(started.elapsed()));
                    events.post("STALL", &summary, &tail_text(screen.as_bytes(), knobs));
                }
            }
            Ok(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    fn knobs(lines: usize, bytes: usize) -> Knobs {
        Knobs {
            default_seat: String::new(), stall_s: 1.0, poll_s: 0.1, post_lines: lines, post_bytes_max: bytes, stall_posts_max: 1,
            pty: false, log_dir: PathBuf::new(), retention_days: 0.0,
        }
    }

    #[test]
    fn the_words_read_one_form_or_refuse() {
        let ask = parse(&w(&["--to", "s", "--dry-run", "--", "cargo", "--help", "--to"])).unwrap();
        assert_eq!(ask.command, w(&["cargo", "--help", "--to"]), "everything after -- is the command's");
        assert_eq!((ask.to.as_deref(), ask.dry_run), (Some("s"), true));
        assert_eq!(parse(&w(&["--pane", "work", "--host", "tmux"])).unwrap().pane.as_deref(), Some("work"));
        assert_eq!(parse(&w(&["--stall", "30", "--", "x"])).unwrap().stall.as_deref(), Some("30"));
        let (min, max) = shipped_bounds("watch.stall_s");
        assert!(min.is_some() && max.is_some(), "--stall is held to the catalog's own bounds");
        for bad in [&["--to", "s"][..], &["--pane", "p", "--", "x"], &["--host", "tmux", "--", "x"], &["--to"], &["--to", "a", "--to", "b", "--", "x"], &["x"]] {
            assert!(parse(&w(bad)).is_err(), "{bad:?}");
        }
        assert!(!asks_help(&w(&["--", "cargo", "--help"])), "a command's own --help is the command's");
    }

    #[test]
    fn a_row_quotes_readable_last_lines_within_its_bounds() {
        let raw = b"Script started on x\nold\n\x1b[31mred\x1b[0m\r\nprogress 10%\rprogress 99%\n\x1b]0;title\x07tail\x00\n\n";
        assert_eq!(tail_text(raw, &knobs(3, 1000)), "red\nprogress 99%\ntail");
        assert_eq!(tail_text(raw, &knobs(10, 9)), "tail");
        assert_eq!(tail_text("ééééé".as_bytes(), &knobs(1, 3)), "é", "a cut keeps whole characters");
    }

    #[test]
    fn an_event_names_no_recipient_and_is_journaled() {
        let dir = std::env::temp_dir().join(format!("watch-events-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let channel = fs::File::create(dir.join("channel")).unwrap();
        let events = Events { channel: Some(channel), seat: "seat-a".into(), log: "/w/x.log".into(), journal: dir.join("j.jsonl") };
        events.post("STALL", "quiet", "a\nb");
        let sent = fs::read_to_string(dir.join("channel")).unwrap();
        let record: Value = serde_json::from_str(sent.trim_end()).unwrap();
        assert_eq!(record, json!({"kind": "STALL", "summary": "quiet", "excerpt": "a\nb", "log": "/w/x.log"}), "{sent}");
        assert!(sent.ends_with('\n') && sent.lines().count() == 1, "one line per event");
        let journal = fs::read_to_string(dir.join("j.jsonl")).unwrap();
        assert!(journal.contains("\"sent\":true") && journal.contains("\"seat\":\"seat-a\""), "{journal}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn durations_and_codes_read_as_a_person_reads_them() {
        assert_eq!(took(Duration::from_secs(59)), "59s");
        assert_eq!(took(Duration::from_secs(61)), "1m");
        assert_eq!(took(Duration::from_secs(3661)), "1h01m");
        assert_eq!(code_of(ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(code_of(ExitStatus::from_raw(9)), 137);
    }
}
