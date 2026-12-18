//! Settings (the product knows no assistant tool): `edit_check.command` — shipped EMPTY, so the feature is OFF — with
//! `{file}` the placeholder for the edited file's absolute path; `edit_check.extensions` (a words list; empty means
//! every file); `edit_check.quiet_s`; `edit_check.max_running`; `edit_check.timeout_s`.
//!
//! Flow: the PostToolUse arm of the chain ([`observe`]) records (session, path, mtime) into the worker's pending
//! set — the observation needs the caller's environment for the check to run under, which only the chain holds —
//! and the worker waits out the quiet window, re-statting so an edit during the wait restarts it. A check that
//! parses `file:line[:col]` errors out of the command's output appends rows to the session's
//! `editcheck-findings.jsonl`; [`deliver`] rides the soonest context answer (PreToolUse, PostToolUse, SessionStart,
//! UserPromptSubmit — the events whose answers render notes as `additionalContext`) as one note and stages
//! `editcheck_spend`, whose sink moves the session's delivered cursor past what was shown. A Stop's own answer
//! renders no notes, so a turn-end finding surfaces on the next prompt's first context event.
//!
//! Counting: `.state/editcheck.json` keeps per-seat `ran`/`reported`/`unchecked`/`skipped`; the seat-tools mix
//! gains a fifth bucket column `auto` (fleetd_seats::toolmix `note_check`) so fleet's own runs never read as the
//! seat's pa calls. Old four-column rows still read (auto reads 0). Everything is fail-open.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};

use crate::settle::{append_to, atomic_write_no_sync, session_dir};
use crate::effects::ValidatedEffect;

/// The settings keys. `edit_check.command` shipped EMPTY is the off switch.
pub const COMMAND_KEY: &str = "edit_check.command";
pub const EXTS_KEY: &str = "edit_check.extensions";
pub const QUIET_KEY: &str = "edit_check.quiet_s";
pub const MAXRUN_KEY: &str = "edit_check.max_running";
pub const TIMEOUT_KEY: &str = "edit_check.timeout_s";

const FINDINGS: &str = "editcheck-findings.jsonl";
const DELIVERED: &str = "editcheck-delivered";
const COUNTERS: &str = "editcheck.json";
const LOCK: &str = "editcheck.lock";
/// The findings log's bound: past it the oldest rows drop (deliveries are cursors, so a truncated head just
/// means those findings are gone, never re-sent).
const FINDINGS_MAX: u64 = 512 << 10;
/// The most findings one note carries.
const NOTE_MAX: usize = 20;

static SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct Knobs {
    command: String,
    exts: Vec<String>,
    quiet: Duration,
    max_running: usize,
    timeout: Duration,
}

fn knobs(settings: &BTreeMap<String, Value>) -> Option<Knobs> {
    let command = settings.get(COMMAND_KEY).and_then(Value::as_str)?.trim().to_string();
    if command.is_empty() {
        return None;
    }
    let secs = |key: &str, default: f64| {
        settings
            .get(key)
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && *f > 0.0)
            .unwrap_or(default)
    };
    let exts = settings
        .get(EXTS_KEY)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|e| e.trim().trim_start_matches('.').to_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    Some(Knobs {
        command,
        exts,
        quiet: fleetd_infra::time::safe_duration_secs(secs(QUIET_KEY, 2.0).min(3600.0)),
        max_running: settings
            .get(MAXRUN_KEY)
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .clamp(1, 16) as usize,
        timeout: fleetd_infra::time::safe_duration_secs(secs(TIMEOUT_KEY, 120.0).min(3600.0)),
    })
}

/// What a check thread needs, captured when the edit was seen (the caller's environment included — the check
/// runs with the seat's environment, never the daemon's).
#[derive(Clone)]
struct Snap {
    global_dir: PathBuf,
    sd: PathBuf,
    seat: String,
    session: String,
    environ: Arc<BTreeMap<String, String>>,
    knobs: Knobs,
    mix: fleetd_seats::toolmix::Knobs,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    global_dir: PathBuf,
    session: String,
    path: String,
}

struct Pending {
    mtime: SystemTime,
    not_before: Instant,
    /// A Stop-flushed entry runs at once and does not wait out another quiet window on an mtime mismatch.
    forced: bool,
    snap: Snap,
}

/// `max_running` per seat: checks past the bound are skipped, never queued (a queue would make "at most N at a
/// time" a lie about when they run).
struct Gate {
    cap: usize,
    running: AtomicUsize,
}

impl Gate {
    fn new(cap: usize) -> Self {
        Self { cap, running: AtomicUsize::new(0) }
    }
    fn try_take(&self) -> bool {
        let mut seen = self.running.load(Ordering::SeqCst);
        loop {
            if seen >= self.cap {
                return false;
            }
            match self.running.compare_exchange_weak(seen, seen + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(actual) => seen = actual,
            }
        }
    }
    fn release(&self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Msg {
    Schedule { key: Key, mtime: SystemTime, snap: Box<Snap> },
    Flush { global_dir: PathBuf, session: String },
}

struct Worker {
    tx: Sender<Msg>,
}

static WORKER: OnceLock<Worker> = OnceLock::new();

fn worker() -> &'static Worker {
    WORKER.get_or_init(|| {
        let (tx, rx) = channel::<Msg>();
        let _ = std::thread::Builder::new().name("editcheck".into()).spawn(move || run(rx));
        Worker { tx }
    })
}

fn run(rx: Receiver<Msg>) {
    let mut pending: BTreeMap<Key, Pending> = BTreeMap::new();
    let mut gates: HashMap<String, Arc<Gate>> = HashMap::new();
    loop {
        let now = Instant::now();
        let due: Vec<Key> = pending
            .iter()
            .filter(|(_, p)| p.not_before <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            fire(&mut pending, &mut gates, &key);
        }
        let wait = pending
            .values()
            .map(|p| p.not_before)
            .min()
            .map(|t| t.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(300))
            .clamp(Duration::from_millis(20), Duration::from_secs(30));
        match rx.recv_timeout(wait) {
            Ok(Msg::Schedule { key, mtime, snap }) => {
                pending.insert(
                    key,
                    Pending { mtime, not_before: Instant::now() + snap.knobs.quiet, forced: false, snap: *snap },
                );
            }
            Ok(Msg::Flush { global_dir, session }) => {
                for p in pending.values_mut().filter(|p| p.snap.global_dir == global_dir && p.snap.session == session) {
                    p.not_before = Instant::now();
                    p.forced = true;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// One due entry: still quiet? gate open? then the check itself runs on its own thread so one slow command never
/// holds the worker (or the seat's other files) hostage.
fn fire(pending: &mut BTreeMap<Key, Pending>, gates: &mut HashMap<String, Arc<Gate>>, key: &Key) {
    let Some(p) = pending.remove(key) else { return };
    let path = PathBuf::from(&key.path);
    match std::fs::metadata(&path).and_then(|m| m.modified()) {
        Ok(mtime) if !p.forced && mtime != p.mtime => {
            // Touched since it was scheduled (an edit the hook never saw, or a rewrite): the quiet window restarts.
            pending.insert(key.clone(), Pending { mtime, not_before: Instant::now() + p.snap.knobs.quiet, forced: false, snap: p.snap });
            return;
        }
        Ok(_) => {}
        // Deleted before its check: nothing to check, nothing to count.
        Err(_) => return,
    }
    let gate = Arc::clone(
        gates
            .entry(p.snap.seat.clone())
            .or_insert_with(|| Arc::new(Gate::new(p.snap.knobs.max_running))),
    );
    if !gate.try_take() {
        bump(&p.snap, "skipped");
        return;
    }
    let snap = p.snap;
    let run_snap = snap.clone();
    let run_gate = Arc::clone(&gate);
    let path2 = path.clone();
    match std::thread::Builder::new().name("editcheck-run".into()).spawn(move || {
        run_check(&run_snap, &path2);
        run_gate.release();
    }) {
        Ok(_) => {}
        Err(_) => {
            gate.release();
            bump(&snap, "skipped");
        }
    }
}

/// The check itself: `sh -c` the command with `{file}` expanded, the seat's environment, `timeout_s` bound, output
/// parsed for `file:line[:col]` errors. Runs on a check thread — never the hook's clock.
fn run_check(snap: &Snap, path: &Path) {
    let file = path.to_string_lossy().into_owned();
    let cmd = snap.knobs.command.replace("{file}", &file);
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    let spawned = std::process::Command::new("sh")
        .arg("-c")
        .arg(&cmd)
        .current_dir(&dir)
        .env_clear()
        .envs(snap.environ.iter())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let Ok(mut child) = spawned else {
        bump(snap, "unchecked");
        return;
    };
    let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        bump(snap, "unchecked");
        return;
    };
    // Drain both pipes on their own threads so a chatty check cannot deadlock on a full pipe buffer.
    let t_out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut out, &mut buf);
        buf
    });
    let t_err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut err, &mut buf);
        buf
    });
    let deadline = Instant::now() + snap.knobs.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(_) => break Err(()),
        }
    };
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&stderr));
    let findings = parse_errors(&text);
    bump(snap, "ran");
    if findings.is_empty() {
        // Exit 2 is the checker's own "not checked"; a timeout or an unparseable failure reads the same to the seat.
        if status.as_ref().ok().and_then(|s| s.code()) != Some(0) {
            bump(snap, "unchecked");
        }
        return;
    }
    append_findings(&snap.sd, &findings);
    bump(snap, "reported");
    let _ = fleetd_seats::toolmix::note_check(&snap.global_dir, &snap.mix, &snap.seat, now_epoch());
}

/// `file:line[:col] [severity] [code]: message` out of a checker's output — the shape the configured checker prints for
/// errors. A line with no `file:line` anchor is chatter, never a finding.
fn parse_errors(text: &str) -> Vec<(String, u64, String)> {
    text.lines()
        .filter_map(|line| {
            let bytes = line.as_bytes();
            for (i, &b) in bytes.iter().enumerate() {
                if b != b':' {
                    continue;
                }
                let rest = &line[i + 1..];
                let digits = rest.bytes().take_while(|c| c.is_ascii_digit()).count();
                if digits == 0 {
                    continue;
                }
                let tail = &rest[digits..];
                if !(tail.starts_with(':') || tail.starts_with(' ') || tail.is_empty()) {
                    continue;
                }
                let line_no: u64 = rest[..digits].parse().ok()?;
                let mut msg = tail;
                if let Some(r) = msg.strip_prefix(':') {
                    let cols = r.bytes().take_while(|c| c.is_ascii_digit()).count();
                    let after = &r[cols..];
                    msg = if cols > 0 && (after.starts_with(':') || after.starts_with(' ') || after.is_empty()) {
                        after
                    } else {
                        r
                    };
                }
                let msg = msg.trim_start_matches([':', ' ']).trim().to_string();
                let file = line[..i].trim().to_string();
                if file.is_empty() || line_no == 0 {
                    continue;
                }
                return Some((file, line_no, msg));
            }
            None
        })
        .collect()
}

fn append_findings(sd: &Path, findings: &[(String, u64, String)]) {
    let path = sd.join(FINDINGS);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > FINDINGS_MAX {
            // Keep the tail half on a row boundary: deliveries are cursors, so dropped rows are simply gone.
            if let Ok(raw) = fleetd_infra::fs::read_regular(&path) {
                let keep_from = raw.len() / 2;
                let start = raw[keep_from..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| keep_from + i + 1)
                    .unwrap_or(raw.len());
                let _ = atomic_write_no_sync(&path, &raw[start..], 0o600);
                // The byte cursor no longer names a place in the rewritten file: drop it so the kept tail is
                // delivered once more rather than never.
                let _ = std::fs::remove_file(sd.join(DELIVERED));
            }
        }
    }
    let at = now_epoch();
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut body = String::new();
    for (file, line, msg) in findings.iter().take(NOTE_MAX * 4) {
        let row = serde_json::json!({"id": id, "at": at, "file": file, "line": line, "msg": msg});
        body.push_str(&row.to_string());
        body.push('\n');
    }
    if let Some(mut f) = append_to(&path, &mut std::fs::OpenOptions::new()) {
        use std::io::Write;
        let _ = f.write_all(body.as_bytes());
    }
}

/// `.state/editcheck.json` per-seat counters under one lock: `ran` every execution, `reported` findings shown,
/// `unchecked` ran without a verdict (exit 2 "not checked", timeout, spawn failure), `skipped` the max_running
/// overflow — silent but counted, as the spec asks.
fn bump(snap: &Snap, field: &str) {
    let dir = snap.global_dir.join(".state");
    let _ = std::fs::create_dir_all(&dir);
    let lock = dir.join(LOCK);
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) else {
        return;
    };
    let path = dir.join(COUNTERS);
    let mut doc: Value = fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| serde_json::json!({"v": 1, "seats": {}}));
    if !doc["seats"].is_object() {
        doc["seats"] = serde_json::json!({});
    }
    let Some(seats) = doc["seats"].as_object_mut() else { return };
    let row = seats.entry(snap.seat.clone()).or_insert_with(|| serde_json::json!({}));
    let n = row.get(field).and_then(Value::as_i64).unwrap_or(0) + 1;
    row[field] = Value::from(n);
    let _ = atomic_write_no_sync(&path, format!("{doc}\n").as_bytes(), 0o644);
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The edited file a PostToolUse names: `file_path`, `notebook_path` or `path`, whichever the edit tool carries.
fn edited_path(payload: &Map<String, Value>) -> Option<String> {
    let input = payload.get("tool_input").and_then(Value::as_object)?;
    ["file_path", "notebook_path", "path"]
        .iter()
        .filter_map(|k| input.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|p| !p.is_empty())
        .map(str::to_string)
}

/// The PostToolUse observation: an edit tool's call records (session, path) into the worker's pending set. Called
/// from the chain's PostToolUse arm on an Allow verdict — the settlement path has no caller environment, and the
/// check must run under the seat's, so the snapshot is taken here where `environ` is in hand.
pub fn observe(global_dir: &Path, settings: &BTreeMap<String, Value>, environ: &BTreeMap<String, String>, payload: &Map<String, Value>) {
    let Some(knobs) = knobs(settings) else { return };
    if payload.contains_key("agent_id") {
        return;
    }
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if !crate::hosted::EDIT_TOOLS.contains(&tool) {
        return;
    }
    let Some(raw) = edited_path(payload) else { return };
    let path = if Path::new(&raw).is_absolute() {
        PathBuf::from(&raw)
    } else {
        environ
            .get("PWD")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
            .join(&raw)
    };
    let path = path.to_string_lossy().into_owned();
    if !knobs.exts.is_empty() {
        let ext = Path::new(&path)
            .extension()
            .map(|e| e.to_string_lossy().trim_start_matches('.').to_lowercase())
            .unwrap_or_default();
        if !knobs.exts.contains(&ext) {
            return;
        }
    }
    let Ok(meta) = std::fs::metadata(&path) else { return };
    let Ok(mtime) = meta.modified() else { return };
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    let seat = crate::facts::seat::chat_name(environ).unwrap_or_else(|| sid.to_string());
    let mix = fleetd_seats::toolmix::Knobs::new(
        settings.get(fleetd_seats::toolmix::DIR_KEY).and_then(Value::as_str),
        settings.get(fleetd_seats::toolmix::WINDOW_KEY).and_then(Value::as_f64),
        settings.get(fleetd_seats::toolmix::BUCKET_KEY).and_then(Value::as_f64),
    );
    let snap = Snap {
        global_dir: global_dir.to_path_buf(),
        sd: session_dir(global_dir, sid),
        seat,
        session: sid.to_string(),
        environ: Arc::new(environ.clone()),
        knobs,
        mix,
    };
    let _ = worker().tx.send(Msg::Schedule {
        key: Key { global_dir: global_dir.to_path_buf(), session: sid.to_string(), path },
        mtime,
        snap: Box::new(snap),
    });
}

/// A Stop's settlement: run every still-pending check for the session now — the turn-end pass the spec asks for.
/// The worker does the running; this only moves the deadlines.
pub fn flush(global_dir: &Path, payload: &Map<String, Value>) {
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    let _ = worker().tx.send(Msg::Flush { global_dir: global_dir.to_path_buf(), session: sid.to_string() });
}

/// The soonest context answer after findings landed carries them as ONE note and stages `editcheck_spend`, whose
/// sink advances the session's delivered cursor past exactly what was shown — findings appended mid-answer are
/// never eaten undelivered. Called from the chain for the events whose answers render notes.
pub fn deliver(global_dir: &Path, payload: &Map<String, Value>, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) {
    if payload.contains_key("agent_id") {
        return;
    }
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    let sd = session_dir(global_dir, sid);
    let path = sd.join(FINDINGS);
    let Ok(meta) = std::fs::metadata(&path) else { return };
    if meta.len() > FINDINGS_MAX * 4 {
        return;
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    let delivered = fleetd_infra::fs::read_regular(&sd.join(DELIVERED))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0) as usize;
    if raw.len() <= delivered {
        return;
    }
    let fresh = &raw[delivered..];
    // Deliver whole rows only: a row still being appended waits for the next answer.
    let end = fresh.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
    if end == 0 {
        return;
    }
    let mut found: Vec<(String, u64, String)> = Vec::new();
    for line in String::from_utf8_lossy(&fresh[..end]).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(file), Some(line_no), Some(msg)) = (
            v.get("file").and_then(Value::as_str),
            v.get("line").and_then(Value::as_u64),
            v.get("msg").and_then(Value::as_str),
        ) else {
            continue;
        };
        found.push((file.to_string(), line_no, msg.to_string()));
    }
    if !found.is_empty() {
        let mut note = format!("[fleet edit-check] automatic check found {} problem(s):", found.len().min(NOTE_MAX));
        for (file, line, msg) in found.iter().take(NOTE_MAX) {
            note.push_str(&format!("\n{file}:{line}: {msg}"));
        }
        if found.len() > NOTE_MAX {
            note.push_str(&format!("\n… and {} more", found.len() - NOTE_MAX));
        }
        notes.push(note);
    }
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "editcheck_spend",
        "args": {"session": sid, "offset": (delivered + end).to_string()},
    })) {
        after.push(effect);
    }
}

/// The spend sink's write: the delivered cursor moves to `offset` (never backwards — an older spend landing after
/// a newer one cannot un-deliver findings).
pub fn spend(global_dir: &Path, session: &str, offset: &str) {
    if session.is_empty() {
        return;
    }
    let Ok(new) = offset.trim().parse::<u64>() else { return };
    let sd = session_dir(global_dir, session);
    let path = sd.join(DELIVERED);
    let old = fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if new > old {
        let _ = atomic_write_no_sync(&path, format!("{new}\n").as_bytes(), 0o600);
    }
}

/// `rung_writes`' Stop arm calls this: a Stop settlement flushes the session's pending checks.
pub fn settle_stop(global_dir: &Path, s: &crate::settle::Settlement) {
    if s.event == crate::Event::Stop {
        flush(global_dir, &s.payload);
    }
}
