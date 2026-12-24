
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::PyJson;
use serde_json::{Map, Value};

use crate::census::{Census, ProcFs, RealProc, Row};
use crate::foldresume::{self, Verbs};
use crate::recipe::WINDOW_NAMES;

/// autocompact.py `USAGE`.
pub const USAGE: &str = "usage: fleet seat autocompact --dry-run [--seat S] [--threshold N] [--once] [--quiet] [--json]\n  Native basic context gauge only; no pane input, state write or recovery.\n  Non-preview and timer installation remain the old release's until the complete recovery owner moves.";

/// autocompact.py's refusal of a non-`--dry-run` call: the harness compacts itself at the window its family's word sets.
pub const NON_DRY_REFUSAL: &str = "fleet seat autocompact: not in 0.1 as an actuator; a claude seat compacts itself at the window its family's `seat.env` word CLAUDE_CODE_AUTO_COMPACT_WINDOW sets at its start (`fleet settings set seat.env ... --because TEXT`), and `fleet seat autocompact --dry-run` reads each seat's context";

const THRESHOLD_REFUSAL: &str = "fleet seat autocompact: --threshold wants a positive finite percent";

/// The threshold the gauge prints against when `--threshold` is not given.
pub const THRESHOLD_KEY: &str = "seats.compact_threshold_pct";
/// How much of a transcript's tail the gauge reads (transcripts.py `read`).
const TAIL_KEY: &str = "seats.transcript_tail_bytes";

/// harnesses.py `CLAUDE_NATIVE` / `CLAUDE_PROXY`: the seats the gauge reads when no `--seat` names one.
const CLAUDE_HARNESSES: [&str; 2] = ["claude-native", "claude-proxy"];

/// What one call asked, once its words parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub seat: Option<String>,
    pub threshold: Option<f64>,
    pub json: bool,
}

/// Python's `float(raw)` held to a positive finite percent.
fn percent(raw: &str) -> Option<f64> {
    raw.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0)
}

pub fn ask(rest: &[String]) -> Result<Ask, CliAnswer> {
    let flags = match fleetd_infra::argv::verb_parse(rest, &["--seat", "--threshold"], &["--once", "--dry-run", "--quiet", "--json"]) {
        Ok((words, flags)) if words.is_empty() => flags,
        Ok(_) | Err(fleetd_infra::argv::VerbStop::Usage(_)) => return Err(CliAnswer::refuse(2, USAGE.to_owned())),
        Err(fleetd_infra::argv::VerbStop::NotServed(flag)) => return Err(CliAnswer::refuse(2, format!("{flag} is not served here\n{USAGE}"))),
    };
    let seat = flags.get("--seat").cloned().flatten();
    if seat.as_deref().is_some_and(|seat| !crate::record::valid_name(seat)) {
        return Err(CliAnswer::refuse(2, USAGE.to_owned()));
    }
    if !flags.contains_key("--dry-run") {
        return Err(CliAnswer::refuse(2, NON_DRY_REFUSAL.to_owned()));
    }
    let threshold = match flags.get("--threshold").cloned().flatten() {
        Some(raw) => Some(percent(&raw).ok_or_else(|| CliAnswer::refuse(2, THRESHOLD_REFUSAL.to_owned()))?),
        None => None,
    };
    Ok(Ask { seat, threshold, json: flags.contains_key("--json") })
}

/// One seat's reading, in Python's row order (autocompact.py `read`: the row it starts, then each `row.update`).
struct SeatRow {
    row: PyJson,
}

impl SeatRow {
    fn new(seat: &str, registered: Option<&Value>) -> Self {
        let row = PyJson::obj([
            ("seat", PyJson::str(seat)),
            ("registered_session", registered.map_or(PyJson::Null, PyJson::from)),
            ("ctx_tokens", PyJson::Null),
            ("pct", PyJson::Null),
            ("window", PyJson::Null),
            ("status", PyJson::str("UNKNOWN")),
            ("why", PyJson::Null),
            ("basic", PyJson::Bool(true)),
        ]);
        SeatRow { row }
    }

    fn unknown(mut self, why: &str) -> Self {
        self.row.set("why", PyJson::str(why));
        self
    }

    fn text(&self) -> String {
        let seat = self.row.get("seat").and_then(PyJson::as_str).unwrap_or_default();
        let number = |key: &str| match self.row.get(key) {
            Some(PyJson::Float(f)) => Some(*f),
            Some(PyJson::Int(digits)) => digits.parse::<f64>().ok(),
            _ => None,
        };
        let said = match (number("pct"), number("window")) {
            (Some(pct), Some(window)) => format!("{pct:.1}% of {}k", (window as i64).div_euclid(1000)),
            _ => format!("UNKNOWN \u{2014} {}", self.row.get("why").and_then(PyJson::as_str).unwrap_or("None")),
        };
        format!("{seat:<8} {said}")
    }
}

/// The gauge: each named seat's (or each registered Claude seat's) context against its window. `names` is the register's
/// seats, read once; `census` the one walk the binding and the window rule read.
pub fn gauge(ask: &Ask, verbs: &dyn Verbs, names: &BTreeSet<String>, census: &Census) -> CliAnswer {
    let settings = verbs.settings();
    let threshold = match ask.threshold {
        Some(threshold) => threshold,
        None => match settings.get(THRESHOLD_KEY) {
            Ok(Value::Number(n)) => match n.as_f64().filter(|v| v.is_finite() && *v > 0.0) {
                Some(v) => v,
                None => return CliAnswer::refuse(2, THRESHOLD_REFUSAL.to_owned()),
            },
            Ok(Value::String(raw)) => match percent(&raw) {
                Some(v) => v,
                None => return CliAnswer::refuse(2, THRESHOLD_REFUSAL.to_owned()),
            },
            Ok(_) => return CliAnswer::refuse(2, THRESHOLD_REFUSAL.to_owned()),
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat autocompact: setting {THRESHOLD_KEY}: {why}")),
        },
    };
    let tail = match settings.number(TAIL_KEY) {
        Ok(n) if n > 0.0 => n as u64,
        Ok(n) => return CliAnswer::refuse(1, format!("fleet seat autocompact: setting {TAIL_KEY} is {n}, not a positive byte count")),
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat autocompact: {why}")),
    };
    let seats: Vec<String> = match &ask.seat {
        Some(seat) => vec![seat.clone()],
        None => names
            .iter()
            .filter(|seat| {
                let record = verbs.record(seat).ok().flatten();
                record.as_ref().and_then(|r| r.get("harness")).and_then(Value::as_str).is_some_and(|h| CLAUDE_HARNESSES.contains(&h))
            })
            .cloned()
            .collect(),
    };
    let rows: Vec<SeatRow> = seats.iter().map(|seat| read(verbs, census, seat, tail)).collect();
    if ask.json {
        let result = PyJson::obj([
            ("rows", PyJson::Array(rows.into_iter().map(|r| r.row).collect())),
            ("fired", PyJson::Array(Vec::new())),
            ("alarms", PyJson::Array(Vec::new())),
            ("threshold", PyJson::Float(threshold)),
            ("basic", PyJson::Bool(true)),
        ]);
        return CliAnswer::out(0, vec![fleetd_infra::pyjson::dumps_spaced(&result)]);
    }
    if rows.is_empty() {
        return CliAnswer::out(0, vec!["autocompact: no seats minted".to_owned()]);
    }
    CliAnswer::out(0, rows.iter().map(SeatRow::text).collect())
}

/// The session the seat's live process runs, bound to its config home (transcripts.py `Transcripts.binding`), or why it
/// is UNKNOWN.
pub(crate) fn binding(seat: &str, record: &Map<String, Value>, census: &Census) -> Result<(String, String), &'static str> {
    if foldresume::fold_port(record).is_some() {
        return Err("transcript UNKNOWN: this family's transcript requires a family adapter, which fleet 0.1 does not carry");
    }
    let Some(home) = record.get("config_home").and_then(Value::as_str).filter(|home| home.starts_with('/')) else {
        return Err("seat config home UNKNOWN");
    };
    if !census.complete() {
        return Err("live session binding UNKNOWN: process census incomplete");
    }
    let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
    let mut mains: Vec<&Row> = census.rows.iter().filter(|row| pids.contains(&row.pid) && !row.child).collect();
    let node = record.get("node").and_then(Value::as_str).filter(|node| !matches!(*node, "" | "hub" | "local"));
    if node.is_some() && mains.len() > 1 {
        return Err("live session binding UNKNOWN: ambiguous node processes");
    }
    let harness = record.get("harness").and_then(Value::as_str);
    if node.is_none() && harness.is_some_and(|h| CLAUDE_HARNESSES.contains(&h)) {
        // A separately launched CLI may inherit the seat's name without running its Claude session: drop only positively
        // foreign rows, and only when the seat names none of them and a Claude row is present.
        let foreign = |row: &&Row| matches!(row.cli, "vendor" | "codex");
        if mains.iter().any(foreign) {
            let pid = record.get("session_pid").and_then(Value::as_i64).filter(|pid| *pid != 0);
            if pid.is_some_and(|pid| mains.iter().filter(|row| foreign(row)).any(|row| i64::from(row.pid) == pid)) || !mains.iter().any(|row| row.cli == "claude") {
                return Err("live process/config-home binding UNKNOWN");
            }
            mains.retain(|row| !foreign(row));
        }
    }
    let home_real = realpath(Path::new(home));
    if mains.iter().any(|row| row.home.as_deref().filter(|h| !h.is_empty()).is_none_or(|h| realpath(Path::new(h)) != home_real)) {
        return Err("live process/config-home binding UNKNOWN");
    }
    let session = if mains.is_empty() {
        record.get("session").and_then(Value::as_str).map(str::to_owned)
    } else {
        let sessions: BTreeSet<Option<&str>> = mains.iter().map(|row| row.session.as_deref()).collect();
        if sessions.len() != 1 || sessions.contains(&None) {
            return Err("live session UNKNOWN or ambiguous");
        }
        sessions.into_iter().next().flatten().map(str::to_owned)
    };
    let Some(session) = session.filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))) else {
        return Err("seat session UNKNOWN");
    };
    if node.is_some() {
        return Err("the node's transcript content is not bound here");
    }
    Ok((home.to_owned(), session))
}

/// Python's `os.path.realpath` for a home that may not exist: the canonical path, else the path as given.
fn realpath(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// autocompact.py `read(seat)`: one seat's row.
fn read(verbs: &dyn Verbs, census: &Census, seat: &str, tail: u64) -> SeatRow {
    let record = verbs.record(seat).ok().flatten().filter(|record| !crate::pytext::py_truthy(record.get("error")));
    let base = SeatRow::new(seat, record.as_ref().and_then(|r| r.get("session")));
    let Some(record) = record.filter(|record| !record.is_empty()) else { return base.unknown("seat record UNKNOWN") };
    let (home, session) = match binding(seat, &record, census) {
        Ok(bound) => bound,
        Err(why) => return base.unknown(why),
    };
    let Some(path) = crate::facts::newest_transcript(&home, &session) else {
        return base.unknown("no transcript to read (no session bound to this seat) \u{2014} a drop here cannot be seen");
    };
    let Some(lines) = crate::gather::tail_lines(&path, tail) else {
        return base.unknown("transcript vanished or could not be read");
    };
    let reading = foldresume::context_reading(&lines);
    let mut row = base.row;
    let int = |n: Option<i64>| n.map_or(PyJson::Null, PyJson::int);
    row.set("session", PyJson::str(&session));
    row.set("transcript", PyJson::str(&path.to_string_lossy()));
    row.set("ctx_tokens", int(reading.tokens));
    row.set("model", PyJson::from(&reading.model));
    row.set("reading_at", reading.at.map_or(PyJson::Null, PyJson::Float));
    row.set("kind", PyJson::opt(reading.kind));
    match foldresume::context_window(verbs, seat, Some(&record), &session, None, reading.tokens) {
        Err(err) => row.set("why", PyJson::str(&format!("context window UNKNOWN: {err}"))),
        Ok((window, why)) => {
            row.set("window", PyJson::int(window));
            row.set("window_why", PyJson::str(&why));
            match reading.tokens {
                None => row.set("why", PyJson::str("no usage or compact boundary in the transcript tail")),
                Some(_) if window <= 0 => row.set("why", PyJson::str(&format!("context window UNKNOWN: {window} is not a window"))),
                Some(tokens) => {
                    row.set("pct", PyJson::Float(100.0 * tokens as f64 / window as f64));
                    row.set("status", PyJson::str("ok"));
                    row.set("why", PyJson::Null);
                }
            }
        }
    }
    SeatRow { row }
}

/// What a seat's transcript tail says of whether it still answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Answering {
    /// Trailing prompt deliveries whose turn ended in an API error or in no reply at all.
    pub failed_deliveries: usize,
    pub context_pct: Option<f64>,
    /// Why the context, or the whole tail, did not read.
    pub unread: Option<String>,
}

pub(crate) fn answering(verbs: &dyn Verbs, census: &Census, seat: &str, tail: u64) -> Answering {
    let row = read(verbs, census, seat, tail).row;
    let words = |key: &str| row.get(key).and_then(PyJson::as_str);
    let lines = words("transcript").and_then(|path| crate::gather::tail_lines(Path::new(path), tail)).unwrap_or_default();
    Answering {
        failed_deliveries: failed_deliveries(&lines),
        context_pct: match row.get("pct") { Some(PyJson::Float(pct)) => Some(*pct), _ => None },
        unread: words("why").map(str::to_owned),
    }
}

/// The trailing prompts that failed. A prompt is a main-chain `user` record a person or a hook typed (text, not a tool's result,
/// not meta, not a compaction summary); it failed when its last reply before the next prompt is an API error, or it has none.
fn failed_deliveries(lines: &[String]) -> usize {
    // The failed run before the open prompt, and whether the open prompt stands failed; None before the first prompt.
    let (mut run, mut open) = (0, None);
    let settle = |run: usize, open: Option<bool>| match open { Some(true) => run + 1, Some(false) => 0, None => run };
    for record in lines.iter().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
        let flag = |key: &str| crate::pytext::py_truthy(record.get(key));
        match record.get("type").and_then(Value::as_str) {
            _ if flag("isSidechain") => {}
            Some("assistant") if open.is_some() => open = Some(flag("isApiErrorMessage")),
            Some("user") if !flag("isMeta") && !flag("isCompactSummary")
                && !crate::fold::text_of(record.pointer("/message/content").unwrap_or(&Value::Null)).trim().is_empty() => {
                (run, open) = (settle(run, open), Some(true));
            }
            _ => {}
        }
    }
    settle(run, open)
}

// ---------------------------------------------------------------------------------------------------------------------
// The live process's resolved window (autocompact.py `_child_window_env`, `_settings_window_env`, `window`)
// ---------------------------------------------------------------------------------------------------------------------

fn starttime(proc: &RealProc, pid: i32) -> Option<u64> {
    proc.stat(pid).ok().flatten().map(|stat| stat.starttime)
}

fn environ(proc: &RealProc, pid: i32) -> BTreeMap<String, String> {
    proc.file(pid, "environ").map(|raw| crate::wake::waiters::env_of(&raw)).unwrap_or_default()
}

fn window_words(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    WINDOW_NAMES.iter().filter_map(|name| env.get(*name).map(|v| ((*name).to_owned(), v.clone()))).collect()
}

/// The window words the harness RESOLVED, read off its newest live direct child that carries one, else none
/// (autocompact.py `_child_window_env`). A child's environ is the harness's own environment at that child's spawn,
/// after every settings `env` entry was laid over the launch words, so it is the window the harness runs at. A
/// child whose starttime moved while it was read is skipped.
fn child_window_env(proc: &RealProc, pid: i32) -> BTreeMap<String, String> {
    let Ok(tasks) = std::fs::read_dir(proc.root.join(pid.to_string()).join("task")) else { return BTreeMap::new() };
    let mut kids = BTreeSet::new();
    for task in tasks.flatten() {
        // fail-open-allow: autocompact.py _child_window_env skips a thread whose children list will not read
        let Ok(raw) = proc.file(pid, &format!("task/{}/children", task.file_name().to_string_lossy())) else { continue };
        kids.extend(String::from_utf8_lossy(&raw).split_whitespace().filter_map(|word| word.parse::<i32>().ok()));
    }
    let mut born: Vec<(u64, i32)> = kids.into_iter().filter_map(|kid| starttime(proc, kid).map(|start| (start, kid))).collect();
    born.sort_unstable_by(|a, b| b.cmp(a));
    for (start, kid) in born {
        let env = environ(proc, kid);
        if starttime(proc, kid) != Some(start) {
            continue;
        }
        let words = window_words(&env);
        if !words.is_empty() {
            return words;
        }
    }
    BTreeMap::new()
}

/// The window words `<home>/settings.json`'s `env` block held when the process started (autocompact.py
/// `_settings_window_env`): the file counts only when its mtime is not after the start, since a later file may have held
/// anything then. Only string values count.
fn settings_window_env(proc: &RealProc, home: Option<&str>, started_ticks: u64) -> BTreeMap<String, String> {
    let Some(home) = home.filter(|home| !home.is_empty()) else { return BTreeMap::new() };
    let Ok(btime) = crate::gather::Boot::read(&proc.root).epoch else { return BTreeMap::new() };
    let Some(ticks) = fleetd_infra::proc::clock_ticks() else { return BTreeMap::new() };
    let began = btime + started_ticks as f64 / ticks as f64;
    let path = Path::new(home).join("settings.json");
    // fail-open-allow: autocompact.py _settings_window_env: a proof that cannot be read is no proof; the launch environ answers.
    // Bind the timestamp to the bytes read. An atomic replacement between stat and open is not the process's old settings.
    let Ok((raw, meta)) = fleetd_infra::fs::capture_no_follow(&path) else { return BTreeMap::new() };
    if meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9 > began {
        return BTreeMap::new();
    }
    let raw = if raw.is_empty() { b"{}".to_vec() } else { raw };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&raw) else { return BTreeMap::new() };
    let Some(Value::Object(env)) = doc.get("env") else { return BTreeMap::new() };
    WINDOW_NAMES.iter().filter_map(|name| env.get(*name).and_then(Value::as_str).map(|v| ((*name).to_owned(), v.to_owned()))).collect()
}

/// The context window `row`'s live process resolved (autocompact.py `Autocompact.window`), or `None`: its launch
/// environ, the settings words its home provably held at its start laid over it, the newest child's resolved words over
/// both; the smaller of the two names, since the harness compacts at the smaller. A process whose starttime is not the
/// row's (a reused pid) has no window here.
pub fn process_window(proc_root: &Path, row: &Row, home: Option<&str>) -> Option<i64> {
    let proc = RealProc { root: proc_root.to_path_buf() };
    if row.pid <= 0 {
        return None;
    }
    let before = starttime(&proc, row.pid).filter(|start| *start == row.starttime)?;
    let resolved = child_window_env(&proc, row.pid);
    let mut env = environ(&proc, row.pid);
    if starttime(&proc, row.pid) != Some(before) {
        return None;
    }
    env.extend(settings_window_env(&proc, home, before));
    env.extend(resolved);
    WINDOW_NAMES
        .iter()
        .filter_map(|name| env.get(*name))
        .filter(|raw| !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|raw| raw.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .min()
}
