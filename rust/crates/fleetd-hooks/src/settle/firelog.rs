//! Whisper fire log writer and did-it-help checker (gen3 `fleetd/hooks/firelog.py:47-243`):
//! - [`record`]: appends one JSONL turn row per non-fast-path `UserPromptSubmit` to
//!   `<inject.fire_log_dir>/<seat_key>.jsonl`, rotates past `inject.fire_log_max` to `.1`, closes the
//!   session's prior check window ([`close`]), and arms any matching `inject.fire_checks` globs ([`arm`]).
//! - [`followed`]: matches each next main-thread tool call of an armed session against its armed checks
//!   and appends `matched` / `not matched` verdict rows once the answer has left.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::regex::{self, Regex};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::record::{field, Env};

/// One session's armed notes.
pub struct Pending {
    pub seat: Option<String>,
    pub turn: Value,
    pub notes: Vec<(String, Regex)>,
    pub calls: u64,
    /// The seat's fire log the verdicts append to.
    pub path: PathBuf,
}

/// One non-fast-path `UserPromptSubmit` turn's fired/withheld summary (`firelog.turn_line`).
pub(crate) struct Turn<'a> {
    pub seat: Option<&'a str>,
    pub session: Option<&'a str>,
    pub turn: Option<i64>,
    pub arrival: &'a str,
    pub attempt: Option<&'a str>,
    pub now: f64,
    pub fired: &'a [String],
    pub budget: &'a [String],
    pub cap: &'a [String],
    pub cooled: &'a [String],
    pub in_context: usize,
}

/// session -> its armed notes, oldest first (gen3 `_PENDING`, an ordered dict).
static PENDING: Mutex<Vec<(String, Pending)>> = Mutex::new(Vec::new());
/// Guards size-check + rotation in [`append`] (gen3 `_LOCK`).
static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn setting(env: &Env<'_>, key: &str, default: u64) -> u64 {
    env.settings.get(key).and_then(Value::as_u64).unwrap_or(default)
}

/// `firelog._reflex`: prefix bare reflex ids as `reflex:<id>`.
pub(crate) fn reflex_id(id: &str) -> String {
    if id.contains(':') { id.to_string() } else { format!("reflex:{id}") }
}

/// `firelog.seat_key`: `[^A-Za-z0-9._-]` -> `_`, strip leading `.`, empty -> `_unnamed`.
fn seat_key(seat: Option<&str>) -> String {
    let cleaned: String = seat
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    if trimmed.is_empty() { "_unnamed".to_string() } else { trimmed.to_string() }
}

fn log_dir(env: &Env<'_>) -> PathBuf {
    super::expand_dir(env.global_dir, env.settings, env.home, "inject.fire_log_dir", Some("{global}/.state/whisper-fires"))
}

/// Case-sensitive glob matching (`fnmatch.fnmatchcase`: `*`, `?`, `[...]`).
fn fnmatch_case(text: &str, pat: &str) -> bool {
    let (t, p): (Vec<char>, Vec<char>) = (text.chars().collect(), pat.chars().collect());
    let (mut ti, mut pi, mut star, mut match_ti) = (0usize, 0usize, None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if pi < p.len() && p[pi] == '[' {
            if let Some((matched, next_pi)) = match_class(t[ti], &p[pi + 1..]) {
                if matched {
                    ti += 1;
                    pi += 1 + next_pi;
                    continue;
                }
            }
            let Some(sp) = star else { return false };
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_class(c: char, rest: &[char]) -> Option<(bool, usize)> {
    let (neg, start) = match rest.first() {
        Some('!') => (true, 1),
        Some(_) => (false, 0),
        None => return None,
    };
    let mut i = start;
    if i < rest.len() && rest[i] == ']' {
        i += 1;
    }
    while i < rest.len() && rest[i] != ']' {
        i += 1;
    }
    if i >= rest.len() {
        return None;
    }
    let body = &rest[start..i];
    let mut hit = false;
    let mut j = 0;
    while j < body.len() {
        if j + 2 < body.len() && body[j + 1] == '-' {
            if body[j] <= c && c <= body[j + 2] {
                hit = true;
            }
            j += 3;
        } else {
            if body[j] == c {
                hit = true;
            }
            j += 1;
        }
    }
    Some((if neg { !hit } else { hit }, i + 1))
}

fn fire_checks(env: &Env<'_>) -> Vec<(String, Regex)> {
    let Some(arr) = env
        .settings
        .get("inject.fire_checks")
        .or_else(|| crate::facts::catalog_default("inject.fire_checks"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| v.as_str())
        .filter_map(|word| {
            let (glob, rx) = word.split_once('=')?;
            if glob.is_empty() || rx.is_empty() {
                return None;
            }
            Some((glob.to_string(), regex::python(rx).ok()?))
        })
        .collect()
}

/// `firelog.record`: close the session's prior check window, append this turn's line to `<log_dir>/<seat>.jsonl`,
/// and arm any `inject.fire_checks` matching its fired notes. Fail-open: never fails a turn.
pub(crate) fn record(env: &Env<'_>, turn: Turn<'_>) {
    if env.settings.get("inject.fire_log").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let seat = turn.seat.filter(|s| !s.is_empty());
    let session = turn.session.filter(|s| !s.is_empty());
    let path = log_dir(env).join(format!("{}.jsonl", seat_key(seat)));
    if let Some(sid) = session {
        close(env, sid);
    }
    let mut out = PyJson::obj([
        ("t", PyJson::Float((turn.now * 1000.0).round() / 1000.0)),
        ("seat", PyJson::opt(seat)),
        ("turn", turn.turn.map_or(PyJson::Null, PyJson::int)),
        ("session", PyJson::opt(session)),
        ("arrival", PyJson::str(turn.arrival)),
        ("fired", PyJson::Array(turn.fired.iter().map(|s| PyJson::str(s)).collect())),
    ]);
    if let Some(attempt) = turn.attempt.filter(|a| !a.is_empty()) {
        out.set("attempt", PyJson::str(attempt));
    }
    let cap = setting(env, "inject.fire_log_names", 8) as usize;
    let mut withheld = Vec::new();
    let mut counts = Vec::new();
    for (why, ids) in [("budget", turn.budget), ("cap", turn.cap), ("cooled", turn.cooled)] {
        if !ids.is_empty() {
            withheld.push((why.to_string(), PyJson::Array(ids.iter().take(cap).map(|s| PyJson::str(s)).collect())));
            counts.push((why.to_string(), PyJson::int(ids.len() as i64)));
        }
    }
    if !withheld.is_empty() {
        out.set("withheld", PyJson::Object(withheld));
        out.set("n", PyJson::Object(counts));
    }
    if turn.in_context > 0 {
        out.set("in_context", PyJson::int(turn.in_context as i64));
    }
    append(env, &path, &format!("{}\n", pyjson::dumps(&out)));
    if let Some(sid) = session {
        if !turn.fired.is_empty() {
            let checks = fire_checks(env);
            let notes: Vec<(String, Regex)> = turn
                .fired
                .iter()
                .filter_map(|note| checks.iter().find(|(g, _)| fnmatch_case(note, g)).map(|(_, rx)| (note.clone(), rx.clone())))
                .collect();
            if !notes.is_empty() {
                arm(
                    env,
                    sid,
                    Pending {
                        seat: seat.map(str::to_owned),
                        turn: turn.turn.map_or(Value::Null, Value::from),
                        notes,
                        calls: 0,
                        path,
                    },
                );
            }
        }
    }
}

/// `firelog._arm`: hold a turn's checked notes for its session, newest last, at most `inject.fire_check_sessions`.
pub fn arm(env: &Env<'_>, session: &str, pending: Pending) {
    if session.is_empty() || pending.notes.is_empty() {
        return;
    }
    let keep = setting(env, "inject.fire_check_sessions", 256) as usize;
    let mut table = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    table.retain(|(s, _)| s != session);
    table.push((session.to_string(), pending));
    let over = table.len().saturating_sub(keep);
    table.drain(..over);
}

/// `firelog._settle`: a new prompt closes the session's last window; a note acted past without a match is not matched.
pub fn close(env: &Env<'_>, session: &str) {
    if session.is_empty() {
        return;
    }
    let pending = {
        let mut table = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        table.iter().position(|(s, _)| s == session).map(|at| table.remove(at).1)
    };
    if let Some(p) = pending.filter(|p| p.calls > 0) {
        let lines: String = p.notes.iter().map(|(note, _)| verdict(&p, note, "not matched", None)).collect();
        append(env, &p.path, &lines);
    }
}

/// `firelog.action_text`: `<tool>: <what it acted on>`.
fn action_text(payload: &Map<String, Value>) -> String {
    let empty = Map::new();
    let tin = payload.get("tool_input").and_then(Value::as_object).unwrap_or(&empty);
    let what = ["command", "file_path", "notebook_path", "skill", "subagent_type", "description"]
        .iter()
        .find_map(|k| tin.get(*k).filter(|v| super::truthy(v)))
        .and_then(Value::as_str)
        .unwrap_or("");
    format!("{}: {what}", field(payload, "tool_name"))
}

fn verdict(p: &Pending, note: &str, verdict: &str, tool: Option<&str>) -> String {
    let t = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
    let mut out = PyJson::obj([
        ("t", PyJson::Float((t * 1000.0).round() / 1000.0)),
        ("kind", PyJson::str("check")),
        ("seat", PyJson::opt(p.seat.as_deref())),
        ("turn", PyJson::from(&p.turn)),
        ("note", PyJson::str(note)),
        ("verdict", PyJson::str(verdict)),
        ("calls", PyJson::int(p.calls as i64)),
    ]);
    if let Some(tool) = tool {
        out.set("tool", PyJson::str(tool));
    }
    format!("{}\n", pyjson::dumps(&out))
}

/// `firelog.followed`: one main-thread tool call of an armed session: each note matched now, or not matched once the
/// window closes.
pub fn followed(env: &Env<'_>, payload: &Map<String, Value>) {
    let session = field(payload, "session_id");
    if session.is_empty() || payload.get("agent_id").is_some_and(super::truthy) {
        return;
    }
    let text = action_text(payload);
    let tool = text.split(':').next().unwrap_or("").to_string();
    let window = setting(env, "inject.fire_check_calls", 5);
    let (lines, path) = {
        let mut table = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let Some(at) = table.iter().position(|(s, _)| *s == session) else {
            return;
        };
        let p = &mut table[at].1;
        p.calls += 1;
        let mut lines = String::new();
        let notes = std::mem::take(&mut p.notes);
        let mut left = Vec::new();
        for (note, rx) in notes {
            if rx.is_match(&text) {
                lines.push_str(&verdict(p, &note, "matched", Some(&tool)));
            } else {
                left.push((note, rx));
            }
        }
        p.notes = left;
        let path = p.path.clone();
        if p.calls >= window || p.notes.is_empty() {
            let p = table.remove(at).1;
            for (note, _) in &p.notes {
                lines.push_str(&verdict(&p, note, "not matched", None));
            }
        }
        (lines, path)
    };
    if !lines.is_empty() {
        append(env, &path, &lines);
    }
}

/// `firelog._append`: past `inject.fire_log_max` the log rotates to `.1` first; one append, 0600, no symlink follow.
fn append(env: &Env<'_>, path: &Path, lines: &str) {
    let limit = setting(env, "inject.fire_log_max", 4 * 1024 * 1024);
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() > limit => {
            let mut rotated = path.as_os_str().to_os_string();
            rotated.push(".1");
            let _ = fs::rename(path, rotated);
        }
        Ok(_) => {}
        Err(_) => {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
        }
    }
    let mut opts = OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    let Ok(mut f) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
        return;
    };
    if f.metadata().is_ok_and(|m| m.is_file()) {
        let _ = f.write_all(lines.as_bytes());
    }
}

/// The armed fire notes per session (their compiled patterns counted by their text).
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::HeapSize;
    vec![fleetd_infra::heap::Reading::new("hooks.firelog.pending", "settle/firelog.rs:PENDING", "sessions with armed notes").read(&PENDING, |r, table| {
        let bytes: usize = table
            .iter()
            .map(|(s, p)| s.heap_bytes() + p.seat.heap_bytes() + p.turn.heap_bytes() + p.path.heap_bytes() + p.notes.iter().map(|(n, _)| n.capacity() + 1024).sum::<usize>())
            .sum();
        r.entries(table.len()).bytes(bytes as u64)
    })]
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn append_does_not_hang_on_fifo() {
        let dir = std::env::temp_dir().join(format!("g5-firelog-w4-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("seat.jsonl");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());

        let (tx, rx) = mpsc::channel();
        let d_bg = dir.clone();
        let f_bg = fifo.clone();
        let handle = std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &d_bg, state_root: &d_bg, settings: &settings, home: None };
            append(&env, &f_bg, "row\n");
            let _ = tx.send(());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(()) => {
                handle.join().unwrap();
                let _ = fs::remove_dir_all(&dir);
            }
            Err(_) => {
                let _unblock = OpenOptions::new().read(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("firelog::append blocked on a FIFO");
            }
        }
    }
}
