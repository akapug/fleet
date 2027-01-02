//! `fleetc-hook <fleetc> hook --sock S --timeout MS --hello MS`: a tool call's hook, asked without the Go runtime.
//!
//! It owns ONE path: the front says ok, and the answer is printed. Everything else is fleetc's, which keeps the restart
//! wait, the holds, the counter rows and the refusals: a call of which nothing was sent is handed over whole, and one
//! the front shed for room is asked again by fleetc; one that was sent and got no usable answer is handed over with
//! `--lost CODE`, so it is counted and judged there and never evaluated twice. It never ends 0 on its own account.

use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The protocol's bound on one frame (go/client/internal/proto MaxFrameBytes).
const MAX_FRAME: usize = 16 << 20;
/// A tool_response past this many bytes is sent as its head, size and hash, byte for byte as fleetc sends it
/// (go/client/cmd/fleet current_hook_frame_cap.go capHookPayload); go/client/cmd/fleet/testdata holds both to one answer.
const RESPONSE_HEAD: usize = 4096;
/// The setting that moves that bound. A seat that sets it is fleetc's: its settings files are read there alone.
const HEAD_SETTING: &[u8] = b"tool_response_head_bytes";
/// The events asked here: the per-call ones. An event that claims or carries something is fleetc's.
const EVENTS: [&str; 3] = ["PreToolUse", "PostToolUse", "PostToolUseFailure"];
const STOP_WAIT: &str = "FLEET_HOOK_STOP_WAIT_MS";
/// Default patience (8 s) and hello (2 s) for the three per-call events when omitted from the shortened hook line.
const DEFAULT_PATIENCE_MS: u64 = 8000;
const DEFAULT_HELLO_MS: u64 = 2000;

struct Line {
    sock: PathBuf,
    timeout: Duration,
    hello: Duration,
}

/// Derive `<global>` when `fleetc` sits inside `<global>/artifacts/fleet/<channel>/{live|releases/<sha>}/bin/fleetc`.
fn global_from_fleetc(fleetc: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(fleetc).unwrap_or_else(|_| fleetc.to_path_buf());
    let bin = real.parent()?;
    let rel = bin.parent()?;
    let parent = rel.parent()?;
    let estate = if parent.file_name().and_then(|n| n.to_str()) == Some("releases") {
        parent.parent()?
    } else {
        parent
    };
    let fleet_dir = estate.parent()?;
    if fleet_dir.file_name().and_then(|n| n.to_str()) != Some("fleet") {
        return None;
    }
    let artifacts = fleet_dir.parent()?;
    if artifacts.file_name().and_then(|n| n.to_str()) != Some("artifacts") {
        return None;
    }
    artifacts.parent().map(Path::to_path_buf)
}

fn default_sock_for(fleetc: &Path) -> Option<PathBuf> {
    if let Ok(sock) = std::env::var("FLEETD_SOCK") {
        if !sock.trim().is_empty() {
            return Some(PathBuf::from(sock.trim()));
        }
    }
    for var in ["FLEET_HOME", "MELD_HOME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                if !trimmed.starts_with('/') {
                    return None;
                }
                return Some(PathBuf::from(trimmed).join("_global/fleetd-front/run/fleetd-seat.sock"));
            }
        }
    }
    if let Some(global) = global_from_fleetc(fleetc) {
        return Some(global.join("fleetd-front/run/fleetd-seat.sock"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".fleet/_global/fleetd-front/run/fleetd-seat.sock"))
}

/// True when `FLEET_CHAT_NAME` holds a door pin pointing to a DIFFERENT binary than `fleetc`:
/// in that case the call is handed to `fleetc`, which execs the pinned release.
fn pinned_elsewhere(fleetc: &Path, pins_flag: Option<&Path>) -> bool {
    let Ok(seat) = std::env::var("FLEET_CHAT_NAME") else { return false };
    if seat.is_empty() || seat.contains('/') || seat.contains('\0') || matches!(seat.as_str(), "." | "..") {
        return false;
    }
    let mut dirs = Vec::new();
    if let Some(p) = pins_flag {
        dirs.push(p.to_path_buf());
    } else if let Some(global) = global_from_fleetc(fleetc) {
        dirs.push(global.join("artifacts/fleet/front-seats"));
    }
    let own = std::fs::metadata(fleetc).ok();
    for dir in dirs {
        let pin = dir.join(&seat);
        let Ok(md) = std::fs::symlink_metadata(&pin) else { continue };
        if !md.file_type().is_symlink() {
            continue;
        }
        let target = pin.join("bin/fleetc");
        let Ok(tmd) = std::fs::metadata(&target) else { return true };
        return match own {
            Some(ref o) => o.dev() != tmd.dev() || o.ino() != tmd.ino(),
            None => true,
        };
    }
    false
}

fn line(fleetc: &str, args: &[String]) -> Option<Line> {
    let [verb, rest @ ..] = args else { return None };
    if verb != "hook" || rest.len() % 2 != 0 {
        return None;
    }
    let (mut sock, mut timeout, mut hello, mut event, mut pins) = (None, None, None, None, None);
    for pair in rest.chunks_exact(2) {
        let ms = || pair[1].parse().ok().filter(|ms| *ms > 0).map(Duration::from_millis);
        match pair[0].as_str() {
            "--sock" => sock = Some(PathBuf::from(&pair[1])),
            "--timeout" => timeout = Some(ms()?),
            "--hello" => hello = Some(ms()?),
            "--event" => event = Some(pair[1].as_str()),
            "--pins" => pins = Some(PathBuf::from(&pair[1])),
            _ => return None,
        }
    }
    let fleetc_path = Path::new(fleetc);
    if let Some(ev) = event {
        if !EVENTS.contains(&ev) || pinned_elsewhere(fleetc_path, pins.as_deref()) {
            return None;
        }
        let sock = sock.or_else(|| default_sock_for(fleetc_path))?;
        let timeout = timeout.unwrap_or(Duration::from_millis(DEFAULT_PATIENCE_MS));
        let hello = hello.unwrap_or(Duration::from_millis(DEFAULT_HELLO_MS));
        return Some(Line { sock, timeout, hello });
    }
    if pins.is_some() {
        return None;
    }
    Some(Line { sock: sock?, timeout: timeout?, hello: hello? })
}

/// What came of asking.
enum Asked {
    /// The front's ok answer.
    Answered { out: String, err: String, exit: i32 },
    /// Nothing was evaluated: fleetc makes the whole call.
    Unsent,
    /// Sent, and no usable answer: the code fleetc counts and judges it by, and — when the loss was on the wire —
    /// the one word saying how it ended (hand_over's FLEETC_HOOK_LOST).
    Lost { code: String, word: Option<&'static str> },
}

fn loss_word(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "timed out",
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe => "closed",
        _ => "unreadable",
    }
}

fn left(until: Instant) -> std::io::Result<Duration> {
    Some(until.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero()).ok_or_else(|| std::io::ErrorKind::TimedOut.into())
}

fn send(stream: &mut UnixStream, body: &[u8], until: Instant) -> std::io::Result<()> {
    stream.set_write_timeout(Some(left(until)?))?;
    let size = u32::try_from(body.len()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    stream.write_all(&[&size.to_be_bytes()[..], body].concat())
}

fn fill(stream: &mut UnixStream, buf: &mut [u8], until: Instant) -> std::io::Result<()> {
    let mut at = 0;
    while at < buf.len() {
        stream.set_read_timeout(Some(left(until)?))?;
        match stream.read(&mut buf[at..])? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => at += n,
        }
    }
    Ok(())
}

fn receive(stream: &mut UnixStream, until: Instant) -> std::io::Result<Value> {
    let mut size = [0; 4];
    fill(stream, &mut size, until)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > MAX_FRAME {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; size];
    fill(stream, &mut body, until)?;
    serde_json::from_slice(&body).map_err(|_| std::io::ErrorKind::InvalidData.into())
}

/// Whether no settings file of the front's state root moves the response head; anything unreadable is fleetc's.
fn default_head(sock: &Path) -> bool {
    let Some(root) = sock.parent().and_then(Path::parent) else { return false };
    ["settings-overrides.json", "settings.json"].iter().all(|name| match std::fs::read(root.join(name)) { // fail-open-allow: only an absent file reads as unset
        Ok(text) => !text.windows(HEAD_SETTING.len()).any(|w| w == HEAD_SETTING),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    })
}

/// The request frame, or None where the call is fleetc's from the start.
fn request(line: &Line, payload: &[u8]) -> Option<Vec<u8>> {
    // A published native route picks another socket, which fleetc resolves.
    // Only "there is none" lets the call be asked here: a route that cannot be looked at is fleetc's to judge.
    let unrouted = matches!(line.sock.with_file_name("native-route.json").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound); // fail-open-allow: any other answer hands the call to fleetc
    if !unrouted || payload.len() >= MAX_FRAME - 1024 {
        return None;
    }
    let doc: Value = serde_json::from_slice(payload).ok()?;
    let event = doc.get("hook_event_name")?.as_str()?;
    if !EVENTS.contains(&event) {
        return None;
    }
    let cut = match doc.get("tool_response") {
        Some(_) if !default_head(&line.sock) => return None,
        Some(_) => fleetd_infra::json::go_cut_member(payload, "tool_response", RESPONSE_HEAD)?,
        None => None,
    };
    let mut id = [0; 16];
    std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut id).ok()?; // fail-open-allow: no id, so fleetc makes the call
    let attempt: String = id.iter().map(|b| format!("{b:02x}")).collect();
    // The keys in Go's order; the payload goes as its own bytes.
    let mut body = serde_json::to_vec(&json!({"attempt": attempt, "event": event, "op": "hook"})).ok()?;
    fleetd_infra::json::append_member(&mut body, "payload", cut.as_deref().unwrap_or(payload));
    Some(body)
}

fn ask(line: &Line, payload: &[u8], began: Instant, killed: &AtomicBool) -> Asked {
    let Some(body) = request(line, payload) else { return Asked::Unsent };
    let greeted = began + line.hello.min(line.timeout);
    let hello = || -> std::io::Result<Option<UnixStream>> {
        let mut stream = fleetd_infra::accept::connect_now(&line.sock)?;
        send(&mut stream, json!({"op": "hello", "proto": 1, "client": "fleetc/0.1"}).to_string().as_bytes(), greeted)?;
        let ack = receive(&mut stream, greeted)?;
        let number = |key: &str| ack.get(key).and_then(Value::as_i64).unwrap_or(0);
        let fits = ack.get("ok") == Some(&Value::Bool(true)) && number("min_proto") <= 1 && number("max_proto") >= 1
            && ack.get("max_frame_bytes").and_then(Value::as_u64).is_none_or(|max| body.len() as u64 <= max);
        Ok(fits.then_some(stream))
    };
    let greeted = hello();
    if killed.load(Ordering::Relaxed) {
        return Asked::Lost { code: "killed".to_owned(), word: None };
    }
    let Ok(Some(mut stream)) = greeted else { return Asked::Unsent };
    let until = began + line.timeout;
    // From the first byte of the request the front may have evaluated it.
    let answer = send(&mut stream, &body, until).and_then(|()| receive(&mut stream, until));
    if let Err(e) = answer {
        let (code, word) = if killed.load(Ordering::Relaxed) { ("killed", None) } else { ("call_failed", Some(loss_word(&e))) };
        return Asked::Lost { code: code.to_owned(), word };
    }
    let answer = answer.expect("checked above");
    let text = |key: &str| answer.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    match answer.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            let exit = answer.get("exit").and_then(Value::as_i64).and_then(|e| i32::try_from(e).ok()).unwrap_or(0);
            Asked::Answered { out: text("action"), err: text("stderr"), exit }
        }
        Some(false) => {
            let (code, detail) = (text("error"), text("detail"));
            // Refused before any rule ran (go/client/cmd/fleet main.go: shed, and an older front's `attempt`).
            let shed = code == "hook_unavailable" && (detail == "over the in-flight limit" || detail == "the hook queue is full");
            if shed || code == "work_saturated" || code == "unsupported_field" {
                Asked::Unsent
            } else if code.is_empty() {
                Asked::Lost { code: "call_failed".to_owned(), word: None }
            } else {
                Asked::Lost { code, word: None }
            }
        }
        None => Asked::Lost { code: "call_failed".to_owned(), word: None },
    }
}

/// fleetc makes the call, on the payload read here; its exit is the hook's.
fn hand_over(fleetc: &str, args: &[String], lost: Option<&str>, word: Option<&str>, payload: &[u8], began: Instant) -> i32 {
    let mut command = Command::new(fleetc);
    command.args(args).stdin(Stdio::piped());
    if let Some(code) = lost {
        command.args(["--lost", code]);
        command.env("FLEETC_HOOK_WAITED_MS", began.elapsed().as_millis().to_string());
        match word {
            Some(word) => { command.env("FLEETC_HOOK_LOST", word); }
            None => { command.env_remove("FLEETC_HOOK_LOST"); }
        }
    } else {
        command.env_remove("FLEETC_HOOK_WAITED_MS");
        command.env_remove("FLEETC_HOOK_LOST");
    }
    // The row's timeout has run since this call began, so what fleetc may wait for a stopped server is that much less.
    if let Some(room) = std::env::var(STOP_WAIT).ok().and_then(|ms| ms.parse::<u128>().ok()) {
        command.env(STOP_WAIT, room.saturating_sub(began.elapsed().as_millis()).to_string());
    }
    let ran = command.spawn().and_then(|mut child| {
        if let Some(mut stdin) = child.stdin.take() {
            // A client that answered without reading all of it closed the pipe: its exit still stands.
            let _ = stdin.write_all(payload);
        }
        child.wait()
    });
    match ran {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("fleetc-hook: {}: {e}", Path::new(fleetc).display());
            1
        }
    }
}

/// A turn that began meanwhile (only a prompt's line names its source) would be shown as done by a late Stop, so none goes then.
const TELL_ORCA: &str = r#"sleep 1; tail -c "+$3" "$2" 2>/dev/null | grep -q '"promptSource"' || printf %s "$1" | /bin/sh "$0""#;

/// Claude Code asks no Stop hook on a turn that a tool call's answer ended, and Orca would show that agent at work for up
/// to half an hour. So its own hook hears the Stop here: later than the tool call's own event, which would cancel it.
/// `asked`: fleetc had the answer and runs this program for it, and names the agent's process.
fn tell_orca(payload: &[u8], answer: &str, asked: bool) {
    let ends = serde_json::from_str::<Value>(answer).is_ok_and(|a| a.get("continue") == Some(&Value::Bool(false)));
    let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.is_empty());
    if !ends || !(set("ORCA_PANE_KEY") || set("ORCA_AGENT_PANE")) {
        return;
    }
    let (Some(home), Ok(call)) = (std::env::var_os("HOME"), serde_json::from_slice::<Value>(payload)) else { return };
    let script = Path::new(&home).join(".orca/agent-hooks/claude-hook.sh");
    if call.get("hook_event_name").and_then(Value::as_str) != Some("PostToolUse") || !script.is_file() {
        return;
    }
    let stop = json!({"session_id": call["session_id"], "transcript_path": call["transcript_path"], "cwd": call["cwd"],
        "hook_event_name": "Stop", "stop_hook_active": false});
    let transcript = call.get("transcript_path").and_then(Value::as_str).unwrap_or("");
    let size = std::fs::metadata(transcript).map_or(0, |m| m.len()); // fail-open-allow: an unread transcript is read from its start
    let agent = std::env::var("ORCA_HOOK_AGENT_PID").ok().filter(|_| asked).unwrap_or_else(|| std::os::unix::process::parent_id().to_string());
    let started = Command::new("/bin/sh")
        .args(["-c", TELL_ORCA])
        .arg(script)
        .arg(stop.to_string())
        .arg(transcript)
        .arg((size + 1).to_string())
        .env("ORCA_HOOK_AGENT_PID", agent)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if let Err(e) = started {
        eprintln!("fleetc-hook: Orca was not told that the turn ended: {e}");
    }
}

fn main() {
    let began = Instant::now();
    let args = fleetd_infra::argv::process_args();
    let [fleetc, rest @ ..] = &args[..] else {
        eprintln!("fleetc-hook: usage: fleetc-hook <fleetc> hook --sock S --timeout MS --hello MS");
        std::process::exit(1);
    };
    let mut payload = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut payload) {
        // fleetc's own answer to an unreadable stdin is a refusal.
        eprintln!("fleetc-hook: stdin: {e}");
        std::process::exit(2);
    }
    if fleetc == "--turn-ended" {
        return tell_orca(&payload, r#"{"continue":false}"#, true);
    }
    // The signal the harness stops a hook with ends the wait it interrupts, and fleetc writes the call's row.
    let killed = fleetd_infra::signals::stop_ends_waits();
    let asked = line(fleetc, rest).map_or(Asked::Unsent, |line| ask(&line, &payload, began, killed));
    let exit = match asked {
        Asked::Answered { out, err, exit } => {
            print!("{out}");
            eprint!("{err}");
            let _ = std::io::stdout().flush();
            tell_orca(&payload, &out, false);
            exit
        }
        Asked::Unsent => hand_over(fleetc, rest, None, None, &payload, began),
        Asked::Lost { code, word } => hand_over(fleetc, rest, Some(&code), word, &payload, began),
    };
    std::process::exit(exit);
}
