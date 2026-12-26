
use crate::pytext::py_truthy as truthy;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WAITING_WORDS: [&str; 2] = ["waiting on its own background work", "waiting on its own background"];
pub(crate) const WAITER_WORDS: [&str; 2] = ["fleet chat wait", "chat wait --seat"];
const FAILED_CALL: [&str; 2] = ["Error:", "InputValidationError:"];
const MCP_CONTENT: [&str; 5] = ["text", "image", "resource", "resource_link", "audio"];

pub fn record_dir(global: &Path) -> PathBuf {
    crate::identity::state_dir_of(global).join("recuts")
}

/// `<global>/.state/recuts/<seat>.json`: the switch's own record, never the seat record (`record.rs` keeps that one).
pub fn recut_path(global: &Path, seat: &str) -> PathBuf {
    record_dir(global).join(format!("{seat}.json"))
}

const MAX_RECORD_BYTES: u64 = 1 << 20;
const RECUT_CACHE_CAP: usize = 128;
const RECUT_RACY_NS: i64 = 2_000_000_000;

type RecutStamp = (u64, u64, u64, i64, i64);
type RecutCacheMap = std::collections::HashMap<PathBuf, (RecutStamp, Option<Map<String, Value>>)>;

static RECUT_READ_CACHE: std::sync::OnceLock<std::sync::Mutex<RecutCacheMap>> =
    std::sync::OnceLock::new();

fn settled_recut_stamp(meta: &std::fs::Metadata) -> Option<RecutStamp> {
    use std::os::unix::fs::MetadataExt as _;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = meta.mtime().checked_mul(1_000_000_000)?.checked_add(meta.mtime_nsec())?;
    let ctime_ns = meta.ctime().checked_mul(1_000_000_000)?.checked_add(meta.ctime_nsec())?;
    let now = i64::try_from(fleetd_infra::time::unix_now_ns()?).ok()?;
    (i128::from(now) - i128::from(mtime_ns.max(ctime_ns)) > i128::from(RECUT_RACY_NS))
        .then_some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
}

/// Process-wide heap census reading for the settled stat-keyed recut read cache.
pub fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, shallow_hash, Reading};
    let Some(cache) = RECUT_READ_CACHE.get() else {
        return Vec::new();
    };
    vec![Reading::new(
        "seats.foldswitch.recut_cache",
        "foldswitch.rs:RECUT_READ_CACHE",
        "RECUT_CACHE_CAP",
    )
    .bound(RECUT_CACHE_CAP)
    .read(cache, |r, held| {
        let bytes: usize = shallow_hash(held)
            + held
                .keys()
                .map(|p| bytes_of(p) as usize + 512)
                .sum::<usize>();
        r.entries(held.len()).bytes(bytes as u64).estimate()
    })]
}

pub fn read(global: &Path, seat: &str) -> Option<Map<String, Value>> {
    // A seat name is a path component here: one that is not a valid seat name (`../x`, a slash) names no record.
    if !crate::record::valid_name(seat) {
        return None;
    }
    let (bytes, cut) = fleetd_infra::fs::read_no_follow(&recut_path(global, seat), MAX_RECORD_BYTES, false).ok()?; // fail-open-allow: recut.read answers None for a record that does not read
    if cut {
        return None;
    }
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.as_object().filter(|d| d.get("seat").and_then(Value::as_str) == Some(seat)).cloned()
}

/// Stat-cached read of a seat's switch record for hot read-only rename/listing callers
/// (`as_keeper`, `keeper_of`, `recut_led_names`). Enforces a 2 s racy-clean window so any recent
/// write reads fresh, and never caches missing or unreadable files.
pub fn read_cached(global: &Path, seat: &str) -> Option<Map<String, Value>> {
    if !crate::record::valid_name(seat) {
        return None;
    }
    let path = recut_path(global, seat);
    let pre_stamp = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => settled_recut_stamp(&m),
        _ => return None,
    };
    if let Some(stamp) = pre_stamp {
        if let Ok(guard) = RECUT_READ_CACHE.get_or_init(Default::default).lock() {
            if let Some((held_stamp, cached)) = guard.get(&path) {
                if *held_stamp == stamp {
                    return cached.clone();
                }
            }
        }
    }
    let (bytes, cut, meta) = fleetd_infra::fs::read_no_follow_meta(&path, MAX_RECORD_BYTES, false).ok()?; // fail-open-allow: recut.read answers None for a record that does not read
    let parsed = if cut {
        None
    } else {
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.as_object().filter(|d| d.get("seat").and_then(Value::as_str) == Some(seat)).cloned())
    };
    if let Some(stamp) = settled_recut_stamp(&meta) {
        if let Ok(mut guard) = RECUT_READ_CACHE.get_or_init(Default::default).lock() {
            if guard.len() >= RECUT_CACHE_CAP && !guard.contains_key(&path) {
                guard.clear();
            }
            guard.insert(path, (stamp, parsed.clone()));
        }
    }
    parsed
}

pub fn active(doc: Option<&Map<String, Value>>) -> bool {
    doc.is_some_and(|d| !truthy(d.get("ended")))
}

pub const FENCE_WAIT: Duration = Duration::from_secs(120);

pub fn fenced(global: &Path, seat: &str) -> Result<fleetd_infra::fs::LockGuard, String> {
    if !crate::record::valid_name(seat) {
        return Err(format!("{seat:?} is not a seat name, so it has no switch fence"));
    }
    crate::home::create_private_dir(&record_dir(global)).map_err(|e| format!("{}: {e}", record_dir(global).display()))?;
    fleetd_infra::fs::LockGuard::exclusive_until(&record_dir(global).join(format!("{seat}.lock")), Instant::now() + FENCE_WAIT, Duration::from_millis(50))
        .map_err(|e| format!("the switch fence of {seat} was not taken: {e}"))
}

pub fn write(global: &Path, seat: &str, mut doc: Map<String, Value>) -> Result<(), String> {
    if !crate::record::valid_name(seat) {
        return Err(format!("{seat:?} is not a seat name, so no switch record is written for it"));
    }
    doc.insert("seat".into(), Value::from(seat));
    let text = fleetd_infra::pyjson::dumps_value(&Value::Object(doc), Some(1), true) + "\n";
    fleetd_infra::fs::replace_atomic(&recut_path(global, seat), text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", recut_path(global, seat).display()))
}

pub const KEEPER_SUFFIX: &str = ".keeper";

pub fn keeper_name(seat: &str) -> String {
    format!("{seat}{KEEPER_SUFFIX}")
}

pub fn keeper_of(global: &Path, seat: &str, session: &str) -> Option<Map<String, Value>> {
    if session.is_empty() {
        return None;
    }
    read_cached(global, seat).filter(|d| active(Some(d)) && d.get("keeper_session").and_then(Value::as_str) == Some(session))
}

pub fn as_keeper(global: &Path, seat: &str, session: &str) -> String {
    if keeper_of(global, seat, session).is_some() { keeper_name(seat) } else { seat.to_owned() }
}

pub fn keeper_brief(seat: &str, old: &str, new: &str, keeper_file: &str, running: &[Running]) -> String {
    let work = running.iter().map(|r| format!("{} {} ({})", r.kind, r.what, r.id)).collect::<Vec<_>>().join("; ");
    let work = if work.is_empty() { "none".to_owned() } else { work };
    format!(
        "[ACT] [fleet switch] @{seat} this is for the keeper (session {old}) only: run `echo $CLAUDE_CODE_SESSION_ID`; if it \
         prints {old}, this is YOU, whatever an earlier turn told you about rows for a keeper. Seat {seat} was switched: the lead \
         now runs session {new} in a new pane under the seat's own name, and you are the keeper. You take no new work and no \
         conversation. Write each result of your running work ({work}) with `fleet seat fold note \"<one line>\"` (it goes to \
         {keeper_file} and to the lead as an [ACT] row), then `fleet seat fold done`, and end your turn. Do not re-arm a \
         waiter: your rows go to the lead."
    )
}

pub fn keeper_brief_of(seat: &str, doc: &Map<String, Value>) -> String {
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let running: Vec<Running> = doc.get("running").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    keeper_brief(seat, &text("keeper_session"), &text("lead_session"), &text("keeper_file"), &running)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Running {
    pub id: String,
    pub kind: String,
    pub what: String,
    pub task: Option<String>,
}

/// One positively live isolated subagent bound to the seat's current parent session metadata
/// (`<session>/subagents/agent-<id>.meta.json`). Leaving the session via `/resume` detaches the
/// native `agentId -> worktreePath` continuation binding, so `fold --switch` defers while any
/// such worker lives.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LiveIsolated {
    pub id: String,
    pub agent_id: String,
    pub worktree_path: String,
    pub what: String,
}

/// Python's `str(x)` of a JSON id.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn uuids_in(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    let shape = [8usize, 4, 4, 4, 12];
    let mut out = Vec::new();
    let mut i = 0;
    while i + 36 <= b.len() {
        let mut at = i;
        let ok = shape.iter().enumerate().all(|(k, n)| {
            let run = b[at..at + n].iter().all(|c| hex(*c));
            at += n;
            let dash = k == 4 || b.get(at) == Some(&b'-');
            if k < 4 {
                at += 1;
            }
            run && dash
        });
        if ok {
            out.push(text[i..i + 36].to_owned());
            i += 36;
        } else {
            i += 1;
        }
    }
    out
}

fn notices(text: &str) -> Vec<BTreeMap<&'static str, String>> {
    const OPEN: &str = "<task-notification>";
    const CLOSE: &str = "</task-notification>";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let Some(end) = after.find(CLOSE) else { break };
        let body = &after[..end];
        let mut fields = BTreeMap::new();
        for tag in ["task-id", "tool-use-id", "status", "summary"] {
            let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
            if let Some(s) = body.find(&open) {
                if let Some(e) = body[s + open.len()..].find(&close) {
                    fields.insert(tag, body[s + open.len()..s + open.len() + e].to_owned());
                }
            }
        }
        out.push(fields);
        rest = &after[end + CLOSE.len()..];
    }
    out
}

fn sidecar(path: &Path) -> Option<PathBuf> {
    let plain = fleetd_infra::transcript::plain_name(path);
    let s = plain.to_str()?;
    s.strip_suffix(".jsonl").map(|stem| PathBuf::from(format!("{stem}.rewind.json")))
}

fn copied_lines(path: &Path) -> Result<i64, String> {
    let Some(side) = sidecar(path) else { return Ok(0) };
    let bytes = match std::fs::read(&side) { // fail-open-allow: only an absent sidecar is 0; any other failure is Err below
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", side.display())),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", side.display()))?;
    let doc = doc.as_object().ok_or("fold sidecar is not an object")?;
    let count = ["lines_written", "end_line"].iter().find_map(|k| doc.get(*k).filter(|v| truthy(Some(v))));
    count.and_then(Value::as_i64).ok_or_else(|| "fold has no readable source-line count".to_owned())
}

fn copied_sources(path: &Path) -> Vec<String> {
    let Some(side) = sidecar(path) else { return Vec::new() };
    match std::fs::read(&side) { // fail-open-allow: returns empty vec for a sidecar that does not read; extra ids only widen the census
        Ok(bytes) => uuids_in(&String::from_utf8_lossy(&bytes[..bytes.len().min(1 << 20)])),
        Err(_) => Vec::new(),
    }
}

fn answered_without_launch(result: Option<&Value>, blocks: &[Value]) -> bool {
    match result {
        Some(Value::String(s)) => {
            FAILED_CALL.iter().any(|p| s.starts_with(p))
                || blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result") && b.get("is_error") == Some(&Value::Bool(true)))
        }
        Some(Value::Array(a)) => !a.is_empty() && a.iter().all(|b| b.get("type").and_then(Value::as_str).is_some_and(|t| MCP_CONTENT.contains(&t))),
        _ => false,
    }
}

pub type Alive<'a> = &'a dyn Fn(Option<&str>) -> Option<bool>;
pub type Settle<'a> = &'a dyn Fn(&BTreeSet<String>) -> Option<Vec<String>>;

pub type AliveCensus = std::sync::Arc<dyn Fn(&Path, Option<&str>) -> Option<bool> + Send + Sync>;
/// `(transcript, sessions)` -> the live work's names, the settle census [`Censuses::settle`] binds.
pub type SettleCensus = std::sync::Arc<dyn Fn(&Path, &BTreeSet<String>) -> Option<Vec<String>> + Send + Sync>;
/// `(transcript)` -> when the live harness holding it started, epoch seconds. None when that does not read.
pub type StartedCensus = std::sync::Arc<dyn Fn(&Path) -> Option<f64> + Send + Sync>;

#[derive(Clone)]
pub struct Censuses {
    /// `(transcript, agent id)`: `<transcript stem>/subagents/agent-<id>.jsonl` read running by the census; None (UNKNOWN)
    /// with no id or no such transcript, never a dead agent.
    pub alive: AliveCensus,
    pub settle: SettleCensus,
    /// When the live harness holding this transcript started. A launch older than that ran in a process that is gone: it
    /// holds a relaunch only when [`Censuses::alive`] proves it running. An alive that came from a waiting notice holds
    /// unless the census proves it dead.
    pub started: StartedCensus,
}

/// [`running_background`] with the bound censuses of `path`, or with none when `censuses` is unbound.
pub fn running_background_of(path: &Path, censuses: Option<&Censuses>) -> Result<Option<Vec<Running>>, String> {
    let Some(c) = censuses else { return running_background(path, None, None) };
    let alive = |agent: Option<&str>| (c.alive)(path, agent);
    let settle = |sessions: &BTreeSet<String>| (c.settle)(path, sessions);
    running_background_with(path, Some(&alive), Some(&settle), (c.started)(path))
}

pub fn running_background(path: &Path, alive: Option<Alive<'_>>, settle: Option<Settle<'_>>) -> Result<Option<Vec<Running>>, String> {
    running_background_with(path, alive, settle, None)
}

const BG_SCAN_CACHE_CAP: usize = 32;
const BG_SCAN_ENTRY_MAX_BYTES: usize = 2 * 1024 * 1024;
const BG_SCAN_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const BG_SCAN_SAMPLE_BYTES: usize = 64;
const BG_SCAN_RACY_SMALL_BYTES: u64 = 256 * 1024;
const SEND_GRACE_S: f64 = 120.0;

fn record_ts(rec: &Map<String, Value>) -> Option<f64> {
    rec.get("timestamp")
        .and_then(Value::as_str)
        .and_then(|t| fleetd_infra::time::UtcTimestamp::parse_iso_utc(t).map(|t| t.as_unix_f64()))
}

#[derive(Clone)]
struct CallInfo {
    ignored: bool,
    what: Option<String>,
}

#[cfg(test)]
thread_local! {
    /// Transcript bytes this thread's scans decoded into whole JSON values: the part of a scan that costs CPU.
    static DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Default)]
struct BgScanState {
    calls: BTreeMap<String, CallInfo>,
    launched: BTreeMap<String, &'static str>,
    state: BTreeMap<String, &'static str>,
    ids: Vec<(String, String)>,
    order: Vec<String>,
    lineage: BTreeSet<String>,
    unresolved: Vec<String>,
    inherited_agents: BTreeMap<String, Option<String>>,
    waiting_hold: BTreeSet<String>,
    // Agents revived by `SendMessage`: {launch call: message timestamp}; after SEND_GRACE_S, hold unless census proves ended.
    send_hold: BTreeMap<String, Option<f64>>,
    // Each SendMessage to an agent whose answer is not read yet: {its own call: (the agent's launch, ask timestamp)}.
    sends: BTreeMap<String, (String, Option<f64>)>,
    born: BTreeMap<String, f64>,
    uncertain: bool,
    number: i64,
}

impl BgScanState {
    fn estimated_bytes(&self) -> usize {
        let map_str_overhead = |n: usize| n * 64;
        let calls_b: usize = self
            .calls
            .iter()
            .map(|(k, v)| k.len() + v.what.as_ref().map_or(0, String::len) + 64)
            .sum();
        let ids_b: usize = self.ids.iter().map(|(k, v)| k.len() + v.len() + 48).sum();
        let order_b: usize = self.order.iter().map(|s| s.len() + 24).sum();
        let lineage_b: usize = self.lineage.iter().map(|s| s.len() + 48).sum();
        let unresolved_b: usize = self.unresolved.iter().map(|s| s.len() + 24).sum();
        let inherited_b: usize = self
            .inherited_agents
            .iter()
            .map(|(k, v)| k.len() + v.as_ref().map_or(0, String::len) + 64)
            .sum();
        let waiting_b: usize = self.waiting_hold.iter().map(|s| s.len() + 48).sum();
        let send_hold_b: usize = self.send_hold.keys().map(|k| k.len() + 56).sum();
        let born_b: usize = self.born.keys().map(|k| k.len() + 56).sum::<usize>() + self.sends.iter().map(|(k, (v, _))| k.len() + v.len() + 72).sum::<usize>();
        calls_b
            + map_str_overhead(self.launched.len())
            + map_str_overhead(self.state.len())
            + ids_b
            + order_b
            + lineage_b
            + unresolved_b
            + inherited_b
            + waiting_b
            + send_hold_b
            + born_b
            + 256
    }

    fn id_of(&self, key: &str) -> Option<String> {
        self.ids.iter().find(|(k, _)| k == key).map(|(_, t)| t.clone())
    }

    fn set_id(&mut self, key: String, tool: String, keep: bool) {
        match self.ids.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) if !keep => slot.1 = tool,
            Some(_) => {}
            None => self.ids.push((key, tool)),
        }
    }

    fn by_any(&self, key: &str) -> Option<String> {
        if self.launched.contains_key(key) {
            Some(key.to_owned())
        } else {
            self.id_of(key)
        }
    }

    fn end(&mut self, call: &str) {
        self.state.insert(call.to_owned(), "ended");
        self.waiting_hold.remove(call);
        self.send_hold.remove(call);
        self.sends.retain(|_, (to, _)| to != call);
    }

    fn feed_line(&mut self, raw: &[u8], inherited: i64) {
        self.number += 1;
        let number = self.number;
        if number > inherited {
            match line_may_affect_bg(raw) {
                Affects::Nothing => return,
                Affects::Calls if self.feed_plain_result(raw) => return,
                _ => {}
            }
        }
        self.feed_record(raw, inherited);
    }

    /// A line past the copied prefix that names no launch and no notice changes the scan in one way when it is a tool
    /// result: the calls it answers launched nothing and are forgotten. Read for those ids alone, since the output beside
    /// them is most of what a lead session's tool lines hold. False for any other line, or one of another shape:
    /// [`Self::feed_record`] decodes that whole.
    fn feed_plain_result(&mut self, raw: &[u8]) -> bool {
        let Ok(line) = serde_json::from_slice::<ToolLine>(raw) else { return false };
        match line.kind.as_deref() {
            Some("assistant") => return false,
            Some("user") => {}
            _ => return true,
        }
        let blocks = line.message.and_then(|m| m.content).unwrap_or_default();
        // The answer to a message says whether it reached its agent ([`send_refused`]), so it is read whole.
        if blocks.iter().filter_map(|b| b.tool_use_id.as_deref()).any(|id| self.sends.contains_key(id)) { return false; }
        for block in blocks {
            if let Some(id) = block.tool_use_id.filter(|id| !id.is_empty()) {
                if !self.launched.contains_key(id.as_ref()) && !self.unresolved.iter().any(|u| *u == id) {
                    self.calls.remove(id.as_ref());
                }
            }
        }
        true
    }

    fn feed_record(&mut self, raw: &[u8], inherited: i64) {
        let number = self.number;
        #[cfg(test)]
        DECODED.with(|d| d.set(d.get() + raw.len()));
        let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(raw) else { return };
        let kind = rec.get("type").and_then(Value::as_str).unwrap_or_default();
        // A notice counts only where the harness DELIVERS one, never in a record that replays history.
        if std::str::from_utf8(raw).is_ok_and(|s| s.contains("<task-notification>"))
            && matches!(kind, "user" | "attachment" | "queue-operation")
            && !truthy(rec.get("isCompactSummary"))
        {
            let text = String::from_utf8_lossy(raw).replace("\\n", "\n").replace("\\\"", "\"");
            for fields in notices(&text) {
                let get = |k: &str| fields.get(k).map(String::as_str).unwrap_or_default();
                let call = self.by_any(get("tool-use-id")).or_else(|| self.by_any(get("task-id")));
                if let Some(call) = call {
                    let waiting = WAITING_WORDS.iter().any(|w| get("summary").contains(w));
                    if waiting {
                        self.state.insert(call.clone(), "alive");
                        self.waiting_hold.insert(call.clone());
                        self.send_hold.remove(&call);
                    } else {
                        self.end(&call);
                    }
                }
            }
        }
        let content = rec.get("message").and_then(Value::as_object).and_then(|m| m.get("content"));
        if kind == "assistant" {
            for block in content.and_then(Value::as_array).into_iter().flatten() {
                let Some(id) = block
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|t| *t == "tool_use")
                    .and(block.get("id"))
                    .filter(|i| truthy(Some(i)))
                else {
                    continue;
                };
                let name = block.get("name").and_then(Value::as_str);
                let given = block.get("input").and_then(Value::as_object);
                let word = |k: &str| given.and_then(|g| g.get(k)).filter(|v| truthy(Some(v))).map(py_str);
                let command = word("command");
                let description = word("description");
                let ignored = name == Some("Monitor")
                    || command.as_deref().is_some_and(|c| WAITER_WORDS.iter().any(|w| c.contains(w)));
                let what = description
                    .or_else(|| {
                        command
                            .as_deref()
                            .map(|c| c.chars().take(80).collect::<String>())
                            .filter(|c| !c.is_empty())
                    })
                    .or_else(|| name.map(str::to_owned));
                self.calls.insert(py_str(id), CallInfo { ignored, what });
                match name {
                    Some("TaskStop") => {
                        let key = word("task_id").or_else(|| word("shell_id")).unwrap_or_default();
                        if let Some(call) = self.by_any(&key) {
                            self.end(&call);
                        }
                    }
                    Some("SendMessage") => {
                        let key = word("to").or_else(|| word("agent_id")).unwrap_or_default();
                        if let Some(call) = self.by_any(&key) {
                            if self.launched.get(&call) == Some(&"agent") {
                                self.sends.insert(py_str(id), (call, record_ts(&rec)));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let result = rec.get("toolUseResult");
        if number <= inherited && kind == "user" {
            let blocks: &[Value] = content.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
            let has_result = blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
            let text = content.and_then(Value::as_str);
            let folded_run = text.is_some_and(|c| c.contains("[folded ") && c.contains("tool calls"));
            if (has_result && !result.is_some_and(Value::is_object) && !answered_without_launch(result, blocks))
                || folded_run
            {
                self.uncertain = true;
            }
            if folded_run {
                self.lineage.extend(uuids_in(text.unwrap_or_default()));
            }
        }
        if number <= inherited {
            if let Some(source) = rec.get("fleetFoldRange").and_then(|r| r.get("source")).and_then(Value::as_str) {
                if source.len() == 36 && uuids_in(source).len() == 1 {
                    self.lineage.insert(source.to_owned());
                }
            }
        }
        if kind != "user" {
            return;
        }
        let Some(Value::Array(blocks)) = content else { return };
        let answer_at = record_ts(&rec);
        for block in blocks {
            let Some((call, ask_at)) = block.get("tool_use_id").map(py_str).and_then(|id| self.sends.remove(&id)) else { continue };
            if !send_refused(result, block) {
                let was_alive = self.state.get(&call) == Some(&"alive")
                    && !self.waiting_hold.contains(&call)
                    && !self.send_hold.contains_key(&call);
                self.state.insert(call.clone(), "alive");
                self.waiting_hold.remove(&call);
                if !was_alive {
                    self.send_hold.insert(call, answer_at.or(ask_at));
                }
            }
        }
        let Some(Value::Object(result)) = result else {
            // Non-object toolUseResult (MCP content array, "Error: ..." string, or absent) never launches background
            // work; forget its completed tool_use_ids so MCP/error-heavy sessions stay inside BG_SCAN_ENTRY_MAX_BYTES.
            for block in blocks {
                if let Some(id) = block.get("tool_use_id").filter(|t| truthy(Some(t))).map(py_str) {
                    if !self.launched.contains_key(&id) && !self.unresolved.contains(&id) {
                        self.calls.remove(&id);
                    }
                }
            }
            return;
        };
        let Some(tool_id) = blocks
            .iter()
            .find_map(|b| b.get("tool_use_id").filter(|t| truthy(Some(t))))
            .map(py_str)
        else {
            return;
        };
        let is_async = truthy(result.get("isAsync"))
            || result.get("status").and_then(Value::as_str) == Some("async_launched");
        let agent = result.get("agentId").filter(|a| truthy(Some(a))).map(py_str);
        // A CALL THAT LAUNCHED NOTHING IS FORGOTTEN AT ITS RESULT: the answer names only launches (`calls` is read for
        // those in `order`). Kept, every tool call of a lead seat's session stayed (11k-89k calls, 2-15 MB), past
        // BG_SCAN_ENTRY_MAX_BYTES, so its scan was never cached and each relaunch ask read its whole 0.14-2.2 GB
        // transcript again.
        let launches = is_async || (number > inherited && result.get("backgroundTaskId").is_some_and(|t| truthy(Some(t))));
        for block in blocks {
            if let Some(id) = block.get("tool_use_id").filter(|t| truthy(Some(t))).map(py_str) {
                if !(launches && id == tool_id) && !self.launched.contains_key(&id) && !self.unresolved.contains(&id) {
                    self.calls.remove(&id);
                }
            }
        }
        if number <= inherited {
            // A launch the fold copied from its source belongs to the source's process, unless a resumed harness adopted it.
            if is_async && self.state.get(&tool_id) != Some(&"ended") {
                if !self.unresolved.contains(&tool_id) {
                    self.unresolved.push(tool_id.clone());
                }
                self.inherited_agents.insert(tool_id.clone(), agent.clone());
                if let Some(agent) = agent {
                    self.set_id(agent, tool_id.clone(), true);
                }
            }
            return;
        }
        if is_async {
            self.launched.insert(tool_id.clone(), "agent");
            if let Some(agent) = agent {
                self.set_id(agent, tool_id.clone(), false);
            }
        } else if let Some(task) = result.get("backgroundTaskId").filter(|t| truthy(Some(t))) {
            self.launched.insert(tool_id.clone(), "shell");
            self.set_id(py_str(task), tool_id.clone(), false);
        } else {
            return;
        }
        self.state.entry(tool_id.clone()).or_insert("alive");
        if let Some(at) = record_ts(&rec) {
            self.born.insert(tool_id.clone(), at);
        }
        self.order.push(tool_id);
    }
}

/// A MESSAGE WAKES AN AGENT ONLY WHEN IT REACHED ONE: the harness answers a send it could not deliver ("could not
/// be resumed: No transcript found for agent ID") with `success: false` and no error flag. Read as a resume at the
/// call, six agents that had ended counted as running for ever and held their seat's restart.
fn send_refused(result: Option<&Value>, block: &Value) -> bool {
    result.and_then(|r| r.get("success")).and_then(Value::as_bool) == Some(false) || truthy(block.get("is_error"))
}

/// What a transcript line past the copied prefix can change in the scan.
#[derive(PartialEq, Eq, Debug)]
enum Affects {
    Nothing,
    /// Its calls alone: it names a tool call or its result, and no launch or notice.
    Calls,
    Anything,
}

/// Fast ASCII prefilter for transcript lines past the copied prefix (`number > inherited`):
/// every reachable state transition past the prefix requires at least one of these five tokens.
fn line_may_affect_bg(raw: &[u8]) -> Affects {
    let Ok(s) = std::str::from_utf8(raw) else {
        return Affects::Anything;
    };
    if ["<task-notification>", "isAsync", "async_launched", "backgroundTaskId"].iter().any(|t| s.contains(t)) {
        Affects::Anything
    } else if s.contains("tool_use") {
        Affects::Calls
    } else {
        Affects::Nothing
    }
}

/// The parts of a tool result's line [`BgScanState::feed_plain_result`] reads; every other value is skipped undecoded.
#[derive(serde::Deserialize)]
struct ToolLine<'a> {
    #[serde(rename = "type", borrow, default)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, default)]
    message: Option<ToolMessage<'a>>,
}

#[derive(serde::Deserialize)]
struct ToolMessage<'a> {
    #[serde(borrow, default)]
    content: Option<Vec<ToolBlock<'a>>>,
}

#[derive(serde::Deserialize)]
struct ToolBlock<'a> {
    #[serde(borrow, default)]
    tool_use_id: Option<std::borrow::Cow<'a, str>>,
}

fn push_tail_sample(tail: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.len() >= BG_SCAN_SAMPLE_BYTES {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - BG_SCAN_SAMPLE_BYTES..]);
    } else {
        let combined = tail.len() + chunk.len();
        if combined > BG_SCAN_SAMPLE_BYTES {
            tail.drain(0..combined - BG_SCAN_SAMPLE_BYTES);
        }
        tail.extend_from_slice(chunk);
    }
}

#[derive(Clone)]
struct CachedBgScan {
    dev: u64,
    ino: u64,
    inherited: i64,
    offset: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    head_sample: Vec<u8>,
    tail_sample: Vec<u8>,
    state: BgScanState,
    bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct BgScanCache {
    entries: std::collections::HashMap<PathBuf, CachedBgScan>,
    total_bytes: usize,
    tick: u64,
}

impl BgScanCache {
    fn insert(&mut self, path: PathBuf, mut entry: CachedBgScan) {
        if entry.bytes > BG_SCAN_ENTRY_MAX_BYTES {
            if let Some(old) = self.entries.remove(&path) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            }
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        entry.last_used = self.tick;
        if let Some(old) = self.entries.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.entries.len() >= BG_SCAN_CACHE_CAP
            || (self.total_bytes + entry.bytes > BG_SCAN_CACHE_MAX_BYTES && !self.entries.is_empty())
        {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            }
        }
        self.total_bytes += entry.bytes;
        self.entries.insert(path, entry);
    }
}

static BG_SCAN_CACHE: std::sync::OnceLock<std::sync::Mutex<BgScanCache>> = std::sync::OnceLock::new();

fn bg_scan_cache() -> &'static std::sync::Mutex<BgScanCache> {
    BG_SCAN_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "seats.foldswitch.running_bg_cache",
                "foldswitch.rs:BG_SCAN_CACHE",
                "BG_SCAN_CACHE_CAP",
            )
            .bound(BG_SCAN_CACHE_CAP);
            let Some(held) = BG_SCAN_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, cache| {
                r.entries(cache.entries.len()).bytes(cache.total_bytes as u64).estimate()
            })])
        });
        std::sync::Mutex::new(BgScanCache::default())
    })
}

fn file_meta_stamp(meta: &std::fs::Metadata) -> (u64, u64, u64, i128, i128, bool) {
    // The stamp is fleetd_infra::filecache's; the settled flag is against this reader's own window.
    let stamp = fleetd_infra::filecache::FileStamp::from_meta(meta);
    let mtime_ns = stamp.mtime_ns();
    let ctime_ns = stamp.ctime_ns();
    let settled = fleetd_infra::time::unix_now_ns()
        .is_some_and(|now| now - mtime_ns.max(ctime_ns) > i128::from(RECUT_RACY_NS));
    (stamp.dev, stamp.ino, stamp.len, mtime_ns, ctime_ns, settled)
}

fn verify_samples(file: &mut std::fs::File, entry: &CachedBgScan) -> std::io::Result<bool> {
    let mut head_buf = vec![0u8; entry.head_sample.len()];
    if !head_buf.is_empty() {
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut head_buf)?;
        if head_buf != entry.head_sample {
            return Ok(false);
        }
    }
    let mut tail_buf = vec![0u8; entry.tail_sample.len()];
    if !tail_buf.is_empty() {
        file.seek(SeekFrom::Start(entry.offset - tail_buf.len() as u64))?;
        file.read_exact(&mut tail_buf)?;
        if tail_buf != entry.tail_sample {
            return Ok(false);
        }
    }
    Ok(true)
}

struct ScanLinesOut {
    committed: BgScanState,
    snapshot: BgScanState,
    offset: u64,
    head_sample: Vec<u8>,
    tail_sample: Vec<u8>,
}

fn scan_lines_from(
    file: std::fs::File,
    path: &Path,
    inherited: i64,
    mut committed: BgScanState,
    mut offset: u64,
    mut head_sample: Vec<u8>,
    mut tail_sample: Vec<u8>,
) -> Result<ScanLinesOut, String> {
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut raw = Vec::new();
    let mut snapshot: Option<BgScanState> = None;
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        if raw.ends_with(b"\n") {
            if offset < BG_SCAN_SAMPLE_BYTES as u64 && head_sample.len() < BG_SCAN_SAMPLE_BYTES {
                let take = (BG_SCAN_SAMPLE_BYTES - head_sample.len()).min(raw.len());
                head_sample.extend_from_slice(&raw[..take]);
            }
            push_tail_sample(&mut tail_sample, &raw);
            committed.feed_line(&raw, inherited);
            offset += n as u64;
        } else {
            // Trailing partial line (no terminating newline): include in this call's snapshot without
            // advancing the committed cache cursor past the incomplete line.
            let mut snap = committed.clone();
            snap.feed_line(&raw, inherited);
            snapshot = Some(snap);
            break;
        }
    }
    let snapshot = snapshot.unwrap_or_else(|| committed.clone());
    Ok(ScanLinesOut { committed, snapshot, offset, head_sample, tail_sample })
}

fn scan_transcript_cached(path: &Path, inherited: i64) -> Result<BgScanState, String> {
    let pre_meta = std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file());
    let cached = pre_meta.as_ref().and_then(|meta| {
        let (dev, ino, size, mtime_ns, ctime_ns, settled) = file_meta_stamp(meta);
        let mut guard = bg_scan_cache().lock().ok()?;
        let hit = guard.entries.get(path)?.clone();
        if hit.dev != dev || hit.ino != ino || hit.inherited != inherited {
            return None;
        }
        if size == hit.offset && mtime_ns == hit.mtime_ns && ctime_ns == hit.ctime_ns && settled {
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            if let Some(slot) = guard.entries.get_mut(path) {
                slot.last_used = tick;
            }
            return Some(Ok(hit.state));
        }
        if hit.offset > 0 && size >= hit.offset && (size > hit.offset || size > BG_SCAN_RACY_SMALL_BYTES) {
            return Some(Err(hit));
        }
        None
    });

    if let Some(Ok(state)) = cached {
        return Ok(state);
    }

    let mut file = fleetd_infra::transcript::open_own(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let fd_meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    let (fd_dev, fd_ino, fd_size, fd_mtime_ns, fd_ctime_ns, _) = file_meta_stamp(&fd_meta);

    if let Some(Err(hit)) = cached {
        if fd_dev == hit.dev
            && fd_ino == hit.ino
            && fd_size >= hit.offset
            && verify_samples(&mut file, &hit).unwrap_or(false)
        {
            if fd_size == hit.offset {
                let mut updated = hit.clone();
                updated.mtime_ns = fd_mtime_ns;
                updated.ctime_ns = fd_ctime_ns;
                if let Ok(mut guard) = bg_scan_cache().lock() {
                    guard.insert(path.to_path_buf(), updated);
                }
                return Ok(hit.state);
            }
            file.seek(SeekFrom::Start(hit.offset))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let ScanLinesOut { committed, snapshot, offset, head_sample, tail_sample } = scan_lines_from(
                file,
                path,
                inherited,
                hit.state,
                hit.offset,
                hit.head_sample,
                hit.tail_sample,
            )?;
            let bytes = committed.estimated_bytes() + head_sample.len() + tail_sample.len() + path.as_os_str().len();
            if let Ok(mut guard) = bg_scan_cache().lock() {
                guard.insert(
                    path.to_path_buf(),
                    CachedBgScan {
                        dev: fd_dev,
                        ino: fd_ino,
                        inherited,
                        offset,
                        mtime_ns: fd_mtime_ns,
                        ctime_ns: fd_ctime_ns,
                        head_sample,
                        tail_sample,
                        state: committed,
                        bytes,
                        last_used: 0,
                    },
                );
            }
            return Ok(snapshot);
        }
        file.seek(SeekFrom::Start(0)).map_err(|e| format!("{}: {e}", path.display()))?;
    }

    let ScanLinesOut { committed, snapshot, offset, head_sample, tail_sample } =
        scan_lines_from(file, path, inherited, BgScanState::default(), 0, Vec::new(), Vec::new())?;
    let bytes = committed.estimated_bytes() + head_sample.len() + tail_sample.len() + path.as_os_str().len();
    if let Ok(mut guard) = bg_scan_cache().lock() {
        guard.insert(
            path.to_path_buf(),
            CachedBgScan {
                dev: fd_dev,
                ino: fd_ino,
                inherited,
                offset,
                mtime_ns: fd_mtime_ns,
                ctime_ns: fd_ctime_ns,
                head_sample,
                tail_sample,
                state: committed,
                bytes,
                last_used: 0,
            },
        );
    }
    Ok(snapshot)
}

/// [`running_background`] plus the live harness's start. A call its own story ended (a terminal notice, a TaskStop)
/// stays ended unless `alive` proves its agent running. A launch older than `harness_started` ran in a process that
/// is gone (the harness now holding the session started after it), so it holds only when `alive` proves it running:
/// an unread census does not resurrect it. An alive that came from a waiting notice after that start holds unless
/// `alive` proves it dead. A copied prefix's live work is named, never UNKNOWN.
pub fn running_background_with(path: &Path, alive: Option<Alive<'_>>, settle: Option<Settle<'_>>, harness_started: Option<f64>) -> Result<Option<Vec<Running>>, String> {
    let Ok(inherited) = copied_lines(path) else { return Ok(None) };
    let BgScanState {
        calls,
        mut launched,
        mut state,
        ids,
        mut order,
        mut lineage,
        mut unresolved,
        inherited_agents,
        mut waiting_hold,
        mut send_hold,
        sends,
        born,
        uncertain,
        ..
    } = scan_transcript_cached(path, inherited)?;
    // A message not answered yet may wake its agent.
    for (call, ask_at) in sends.into_values() {
        let was_alive = state.get(&call) == Some(&"alive")
            && !waiting_hold.contains(&call)
            && !send_hold.contains_key(&call);
        waiting_hold.remove(&call);
        state.insert(call.clone(), "alive");
        if !was_alive {
            send_hold
                .entry(call)
                .and_modify(|cur| {
                    *cur = match (*cur, ask_at) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (None, _) | (_, None) => None,
                    };
                })
                .or_insert(ask_at);
        }
    }
    let mut prefix_live: Vec<String> = Vec::new();
    let agent_map: BTreeMap<String, String> =
        ids.iter().filter(|(_, t)| launched.get(t) == Some(&"agent")).map(|(k, t)| (t.clone(), k.clone())).collect();
    let agent_of = |tool: &str| agent_map.get(tool).cloned();
    unresolved.retain(|t| state.get(t) != Some(&"ended"));
    if !unresolved.is_empty() {
        let Some(alive) = alive else { return Ok(None) };
        for tool in &unresolved {
            let agent = agent_of(tool).or_else(|| inherited_agents.get(tool).cloned().flatten());
            match alive(agent.as_deref()) {
                Some(false) => continue,
                Some(true) => {
                    order.push(tool.clone());
                    launched.insert(tool.clone(), "agent");
                    state.insert(tool.clone(), "alive");
                }
                None => return Ok(None),
            }
        }
    }
    if uncertain {
        let Some(settle) = settle else { return Ok(None) };
        lineage.extend(copied_sources(path));
        if let Some(own) = path.file_name().and_then(|n| n.to_str()).and_then(fleetd_infra::transcript::stem) {
            lineage.insert(own.to_owned());
        }
        match settle(&lineage) {
            Some(live) => prefix_live = live,
            None => return Ok(None),
        }
    }
    let now = fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let mut out = Vec::new();
    for tool in &order {
        let kind = launched.get(tool).copied().unwrap_or("agent");
        let mut live = state.get(tool) == Some(&"alive");
        let last_activity = send_hold.get(tool).copied().flatten().or_else(|| born.get(tool).copied());
        let older = harness_started.is_some_and(|start| last_activity.is_some_and(|at| at < start));
        if live && older {
            // Its process is gone: only the census's proof that it still runs holds the relaunch.
            live = alive.is_some_and(|ask| ask(agent_of(tool).as_deref()) == Some(true));
        } else if live && waiting_hold.contains(tool) {
            // Hold unless the census proves it dead. An unread census, or no census, is not proof, so the relaunch keeps the work.
            live = match alive {
                Some(ask) => ask(agent_of(tool).as_deref()) != Some(false),
                None => true,
            };
        } else if live && send_hold.contains_key(tool) {
            let past_grace = send_hold
                .get(tool)
                .copied()
                .flatten()
                .zip(now)
                .is_some_and(|(at, n)| n - at >= SEND_GRACE_S);
            if past_grace {
                live = match alive {
                    Some(ask) => ask(agent_of(tool).as_deref()) != Some(false),
                    None => true,
                };
            }
        } else if !live && kind == "agent" {
            if let Some(alive) = alive {
                live = alive(agent_of(tool).as_deref()) == Some(true);
            }
        }
        if !live {
            continue;
        }
        let info = calls.get(tool);
        if info.is_some_and(|c| c.ignored) {
            continue;
        }
        let what = info.and_then(|c| c.what.clone()).unwrap_or_else(|| kind.to_owned());
        let task = ids.iter().find(|(_, t)| t == tool).map(|(k, _)| k.clone());
        out.push(Running { id: tool.clone(), kind: kind.to_owned(), what, task });
    }
    if let Some(first) = prefix_live.first() {
        let what = format!("{} live call(s) of the copied prefix's sessions, first {first}", prefix_live.len());
        out.push(Running { id: "copied-prefix".to_owned(), kind: "copied".to_owned(), what, task: None });
    }
    Ok(Some(out))
}

const META_SLACK_S: f64 = 2.0;
const MAX_AGENT_META_BYTES: u64 = 65_536;

fn safe_leaf(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && name != "." && name != ".."
}

fn normalize_path(raw: &str) -> PathBuf {
    match std::fs::canonicalize(raw) {
        Ok(canon) => canon,
        Err(_) => {
            let mut out = PathBuf::new();
            for comp in Path::new(raw).components() {
                if !matches!(comp, std::path::Component::CurDir) {
                    out.push(comp);
                }
            }
            out
        }
    }
}

fn same_path(a: &str, b: &str) -> bool {
    normalize_path(a) == normalize_path(b)
}

fn path_within(child: &str, root: &str) -> bool {
    normalize_path(child).starts_with(normalize_path(root))
}

fn modified_secs(meta: &std::fs::Metadata) -> Option<f64> {
    meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

struct MetaDoc {
    doc: Map<String, Value>,
    stat: std::fs::Metadata,
}

#[derive(Clone)]
struct IsolatedCall {
    name: Option<String>,
    description: Option<String>,
    isolation: Option<String>,
}

fn read_no_follow_json(path: &Path, max_bytes: u64) -> Result<Option<MetaDoc>, String> {
    let (bytes, _, stat) = match fleetd_infra::fs::read_no_follow_meta(path, max_bytes, false) {
        Ok(got) => got,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    Ok(Some(MetaDoc { doc, stat }))
}

/// The transcript of `expected_agent` in `dir`, plain or packed by a cold-file cleaner: its file's own stat (the bytes of a
/// packed one open as a new file, whose time is now), when it agrees with this session, agent and worktree.
fn read_child_binding(dir: &Path, expected_session: &str, expected_agent: &str, expected_worktree: &str) -> Result<Option<std::fs::Metadata>, String> {
    let Some((path, meta)) = fleetd_infra::transcript::in_folder(dir, &format!("agent-{expected_agent}")) else { return Ok(None) };
    let file = fleetd_infra::transcript::open_own(&path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw = Vec::new();
    let mut saw_record = false;
    let mut last_cwd: Option<String> = None;
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw).map_err(|err| format!("{}: {err}", path.display()))? == 0 {
            break;
        }
        let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(&raw) else { continue };
        saw_record = true;
        if let Some(sid) = rec.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            if sid != expected_session {
                return Ok(None);
            }
        }
        if let Some(aid) = rec.get("agentId").and_then(Value::as_str).filter(|a| !a.is_empty()) {
            if aid != expected_agent {
                return Ok(None);
            }
        }
        if let Some(cwd) = rec.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            last_cwd = Some(cwd.to_owned());
        }
    }
    if !saw_record {
        return Ok(None);
    }
    if let Some(cwd) = last_cwd {
        if !path_within(&cwd, expected_worktree) {
            return Ok(None);
        }
    }
    Ok(Some(meta))
}

/// Qualify the narrow defer-switch condition for positively live isolated subagents bound to `path`'s own parent
/// session metadata (`<session>/subagents/agent-<id>.meta.json`).
///
/// Only an own-session async launch whose original parent-session metadata still binds a distinct `worktreePath`,
/// whose subagent transcript agrees with this parent session and worktree, that has not ended or been rebound to a
/// different worktree/launch/agent, and that `censuses.alive` positively proves live (`Some(true)`) qualifies.
pub fn live_isolated_of(path: &Path, censuses: Option<&Censuses>) -> Result<Vec<LiveIsolated>, String> {
    let Some(c) = censuses else { return Ok(Vec::new()) };
    let Some(session) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(fleetd_infra::transcript::stem)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Vec::new());
    };
    let Ok(inherited) = copied_lines(path) else { return Ok(Vec::new()) };
    let file = fleetd_infra::transcript::open_own(path)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut raw = Vec::new();
    let mut number = 0i64;
    let mut parent_cwd: Option<String> = None;
    let mut calls: BTreeMap<String, IsolatedCall> = BTreeMap::new();
    let mut launched: BTreeMap<String, String> = BTreeMap::new();
    let mut result_worktrees: BTreeMap<String, String> = BTreeMap::new();
    let mut state: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut ids: Vec<(String, String)> = Vec::new();
    let mut order: Vec<String> = Vec::new();
    let mut sends: BTreeMap<String, String> = BTreeMap::new();
    let id_of = |ids: &[(String, String)], key: &str| ids.iter().find(|(k, _)| k == key).map(|(_, t)| t.clone());

    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw).map_err(|err| format!("{}: {err}", path.display()))? == 0 {
            break;
        }
        number += 1;
        let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(&raw) else { continue };
        let rec_sid = rec.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty());
        let same_parent = rec_sid.is_none_or(|s| s == session);
        if same_parent && !truthy(rec.get("isSidechain")) {
            if let Some(cwd) = rec.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) {
                parent_cwd = Some(cwd.to_owned());
            }
        }
        let kind = rec.get("type").and_then(Value::as_str).unwrap_or_default();
        let by_any = |launched: &BTreeMap<String, String>, ids: &[(String, String)], key: &str| {
            if launched.contains_key(key) { Some(key.to_owned()) } else { id_of(ids, key) }
        };
        if raw.windows(19).any(|w| w == b"<task-notification>")
            && matches!(kind, "user" | "attachment" | "queue-operation")
            && !truthy(rec.get("isCompactSummary"))
        {
            let text = String::from_utf8_lossy(&raw).replace("\\n", "\n").replace("\\\"", "\"");
            for fields in notices(&text) {
                let get = |k: &str| fields.get(k).map(String::as_str).unwrap_or_default();
                if let Some(call) = by_any(&launched, &ids, get("tool-use-id")).or_else(|| by_any(&launched, &ids, get("task-id"))) {
                    let waiting = WAITING_WORDS.iter().any(|w| get("summary").contains(w));
                    if !waiting { sends.retain(|_, to| *to != call); }
                    state.insert(call, if waiting { "alive" } else { "ended" });
                }
            }
        }
        let content = rec.get("message").and_then(Value::as_object).and_then(|m| m.get("content"));
        if kind == "assistant" {
            for block in content.and_then(Value::as_array).into_iter().flatten() {
                let Some(id) = block
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|t| *t == "tool_use")
                    .and(block.get("id"))
                    .filter(|i| truthy(Some(i)))
                else {
                    continue;
                };
                let name = block.get("name").and_then(Value::as_str).map(str::to_owned);
                let given = block.get("input").and_then(Value::as_object);
                let word = |k: &str| given.and_then(|g| g.get(k)).filter(|v| truthy(Some(v))).map(py_str);
                match name.as_deref() {
                    Some("TaskStop") => {
                        let key = word("task_id").or_else(|| word("shell_id")).unwrap_or_default();
                        if let Some(call) = by_any(&launched, &ids, &key) {
                            sends.retain(|_, to| *to != call);
                            state.insert(call, "ended");
                        }
                    }
                    Some("SendMessage") => {
                        let key = word("to").or_else(|| word("agent_id")).unwrap_or_default();
                        if let Some(call) = by_any(&launched, &ids, &key) {
                            sends.insert(py_str(id), call);
                        }
                    }
                    _ => {}
                }
                if number > inherited && same_parent {
                    calls.insert(py_str(id), IsolatedCall { name, description: word("description"), isolation: word("isolation") });
                }
            }
        }
        if kind == "user" {
            for block in content.and_then(Value::as_array).into_iter().flatten() {
                let Some(call) = block.get("tool_use_id").map(py_str).and_then(|id| sends.remove(&id)) else { continue };
                if !send_refused(rec.get("toolUseResult"), block) { state.insert(call, "alive"); }
            }
        }
        if number <= inherited || !same_parent || kind != "user" {
            continue;
        }
        let (Some(Value::Object(result)), Some(Value::Array(blocks))) = (rec.get("toolUseResult"), content) else { continue };
        let Some(tool_id) = blocks.iter().find_map(|b| b.get("tool_use_id").filter(|t| truthy(Some(t)))).map(py_str) else { continue };
        if !calls.contains_key(&tool_id) {
            continue;
        }
        let is_async = truthy(result.get("isAsync")) || result.get("status").and_then(Value::as_str) == Some("async_launched");
        let Some(agent_id) = result.get("agentId").filter(|a| truthy(Some(a))).map(py_str) else { continue };
        if !is_async {
            continue;
        }
        launched.insert(tool_id.clone(), agent_id.clone());
        if let Some(wt) = result.get("worktreePath").and_then(Value::as_str).filter(|w| !w.is_empty()) {
            result_worktrees.insert(tool_id.clone(), wt.to_owned());
        }
        if let Some(slot) = ids.iter_mut().find(|(k, _)| *k == agent_id) {
            slot.1 = tool_id.clone();
        } else {
            ids.push((agent_id, tool_id.clone()));
        }
        state.entry(tool_id.clone()).or_insert("alive");
        order.push(tool_id);
    }

    state.extend(sends.into_values().map(|call| (call, "alive")));

    let subagents_dir = path.with_file_name(session).join("subagents");
    let mut last_wt_owner: BTreeMap<PathBuf, String> = BTreeMap::new();
    for tool_id in &order {
        let Some(agent_id) = launched.get(tool_id) else { continue };
        if let Some(wt) = result_worktrees.get(tool_id) {
            last_wt_owner.insert(normalize_path(wt), agent_id.clone());
        }
        if safe_leaf(agent_id) {
            let meta_path = subagents_dir.join(format!("agent-{agent_id}.meta.json"));
            if let Ok(Some(MetaDoc { doc: meta, .. })) = read_no_follow_json(&meta_path, MAX_AGENT_META_BYTES) {
                if let Some(wt) = meta.get("worktreePath").and_then(Value::as_str).filter(|w| !w.is_empty()) {
                    last_wt_owner.insert(normalize_path(wt), agent_id.clone());
                }
            }
        }
    }

    let mut out = Vec::new();
    for tool_id in &order {
        if state.get(tool_id) != Some(&"alive") {
            continue;
        }
        let Some(agent_id) = launched.get(tool_id) else { continue };
        if !safe_leaf(agent_id) {
            continue;
        }
        let meta_path = subagents_dir.join(format!("agent-{agent_id}.meta.json"));
        let Ok(Some(MetaDoc { doc: meta, stat: meta_stat })) = read_no_follow_json(&meta_path, MAX_AGENT_META_BYTES) else { continue };
        if meta.get("spawnedWithWorktree") == Some(&Value::Bool(false)) {
            continue;
        }
        if let Some(sid) = meta.get("sessionId").or_else(|| meta.get("parentSessionId")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            if sid != session {
                continue;
            }
        }
        if let Some(meta_tid) = meta.get("toolUseId").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            let enclosing = meta.get("enclosingToolUseId").and_then(Value::as_str);
            if meta_tid != tool_id && enclosing != Some(tool_id.as_str()) {
                continue;
            }
        }
        let Some(meta_wt) = meta.get("worktreePath").and_then(Value::as_str).filter(|w| !w.is_empty()) else { continue };
        let call = calls.get(tool_id).cloned().unwrap_or(IsolatedCall { name: None, description: None, isolation: None });
        if call.isolation.as_deref().is_some_and(|v| v != "worktree") {
            continue;
        }
        if let Some(result_wt) = result_worktrees.get(tool_id) {
            if !same_path(result_wt, meta_wt) {
                continue;
            }
        }
        if let Some(cwd) = parent_cwd.as_deref() {
            if same_path(cwd, meta_wt) {
                continue;
            }
        }
        if last_wt_owner.get(&normalize_path(meta_wt)).map(String::as_str) != Some(agent_id.as_str()) {
            continue;
        }
        let Ok(Some(child_stat)) = read_child_binding(&subagents_dir, session, agent_id, meta_wt) else { continue };
        if meta.get("finished") == Some(&Value::Bool(true)) {
            let resumed_after = match (modified_secs(&child_stat), modified_secs(&meta_stat)) {
                (Some(child_t), Some(meta_t)) => child_t > meta_t + META_SLACK_S,
                _ => false,
            };
            if !resumed_after {
                continue;
            }
        }
        if (c.alive)(path, Some(agent_id)) != Some(true) {
            continue;
        }
        let what = call.description.or(call.name).unwrap_or_else(|| "agent".to_owned());
        out.push(LiveIsolated { id: tool_id.clone(), agent_id: agent_id.clone(), worktree_path: meta_wt.to_owned(), what });
    }
    Ok(out)
}

/// Plain-language reason `fold --switch` defers when positively live isolated work is bound to the current parent session.
pub fn defer_reason(isolated: &[LiveIsolated]) -> String {
    format!(
        "{} positively live isolated subagent(s) bound to this parent session's worktree metadata; `/resume` would detach the original agentId -> worktreePath binding, so the switch is deferred until isolated work ends",
        isolated.len()
    )
}

pub fn plan_lines(plan: &Value) -> Vec<String> {
    let s = |k: &str| plan.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let mut out = vec![
        format!("fleet seat fold {} --switch - plan (the fold was made and checked, nothing placed or started):", s("seat")),
        format!("  session now {}; the switch copy would be {}", s("old_session"), s("new_session")),
    ];
    if let Some(fold) = plan.get("fold").filter(|f| f.is_object()) {
        let n = |k: &str| fold.get(k).map(|v| v.to_string()).unwrap_or_else(|| "None".to_owned());
        out.push(format!("  size the harness will read: {} (threshold {}; bound {}); violations {}", n("harness_size"), n("threshold"), n("bound"), n("violation_count")));
    }
    if s("mode") == "defer" {
        let why = plan.get("defer_why").and_then(Value::as_str).unwrap_or("live isolated work is bound to this parent session");
        out.push(format!("  switch deferred: {why}; original parent session {} stays intact:", s("old_session")));
        for r in plan.get("isolated").and_then(Value::as_array).into_iter().flatten() {
            let f = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            out.push(format!("    isolated agent {} {} ({}) -> {}", f("agent_id"), f("what"), f("id"), f("worktree_path")));
        }
        return out;
    }
    if s("mode") == "resume" {
        let work = match plan.get("running").and_then(Value::as_array) {
            Some(running) => format!("its {} background call(s) would keep running and report into the new session", running.len()),
            None => format!("its running work is UNKNOWN ({}), and keeps running whatever it is", plan.get("running_why").and_then(Value::as_str).unwrap_or("unread")),
        };
        out.push(format!("  `/resume {}` would be typed into the seat's own pane and run at its turn end; the process is not restarted, so {work}", s("new_session")));
        for r in plan.get("running").and_then(Value::as_array).into_iter().flatten() {
            let f = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            out.push(format!("    {} {} ({})", f("kind"), f("what"), f("id")));
        }
        return out;
    }
    match plan.get("running").and_then(Value::as_array) {
        None => out.push(format!("  running work UNKNOWN ({}); no handover prediction", plan.get("running_why").and_then(Value::as_str).unwrap_or("unread"))),
        Some(_) if s("mode") == "in-place" => out.push(
            "  nothing runs in the background: the copy would be launched in a new pane at the seat's turn end and the old \
             process would end (fleet seat relaunch --session)".to_owned(),
        ),
        Some(running) => {
            out.push(format!("  {} background call(s) running, so the old process would NOT be relaunched; it would be the keeper:", running.len()));
            for r in running {
                let f = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                out.push(format!("    {} {} ({})", f("kind"), f("what"), f("id")));
            }
            out.push(format!("  the copy would be launched in a new pane as seat {}, as the lead", s("into")));
        }
    }
    out
}

pub fn plan(seat: &str, old: &str, new: &str, running: &Result<Option<Vec<Running>>, String>, resumes: bool, isolated: &[LiveIsolated], fold: Option<&Value>) -> Value {
    let (list, why) = match running {
        Ok(Some(list)) => (Some(list.clone()), None),
        Ok(None) => (None, Some("the running-work count is unreadable".to_owned())),
        Err(e) => (None, Some(e.clone())),
    };
    let defer_why = (resumes && !isolated.is_empty()).then(|| defer_reason(isolated));
    let mode = match &list {
        _ if defer_why.is_some() => "defer",
        _ if resumes => "resume",
        None => "unknown",
        Some(l) if l.is_empty() => "in-place",
        Some(_) => "recut",
    };
    let fold = fold.map(|r| {
        let mut m = Map::new();
        for k in ["harness_size", "estimate", "threshold", "bound", "violation_count"] {
            m.insert(k.into(), r.get(k).cloned().unwrap_or(Value::Null));
        }
        Value::Object(m)
    });
    json!({"seat": seat, "into": seat, "mode": mode, "old_session": old, "new_session": new, "running": list,
           "isolated": isolated, "defer_why": defer_why, "binding_why": Value::Null, "running_why": why, "fold": fold})
}

pub fn status_lines(global: &Path, seat: &str) -> Option<Vec<String>> {
    let doc = read(global, seat)?;
    let mut out = vec![format!("fleet seat fold status {seat}: switch {}", if active(Some(&doc)) { "LIVE" } else { "ended" })];
    for k in ["keeper_session", "keeper_handle", "lead_seat", "lead_session", "lead_handle", "keeper_file", "started", "done", "ended", "notes", "outcome"] {
        let v = doc.get(k).cloned().unwrap_or(Value::Null);
        out.push(format!("  {k}: {}", match v { Value::String(s) => s, Value::Null => "None".to_owned(), other => other.to_string() }));
    }
    out.push(format!("  running at the switch: {}", doc.get("running").and_then(Value::as_array).map_or(0, Vec::len)));
    Some(out)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn read_refuses_path_traversal_and_symlinks() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("foldswitch-harden-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let recuts = record_dir(&global);
        std::fs::create_dir_all(&recuts).unwrap();

        let outside = recuts.parent().unwrap().join("escaped.json");
        std::fs::write(&outside, json!({"seat": "../escaped", "ended": false}).to_string()).unwrap();
        assert!(read(&global, "../escaped").is_none(), "path traversal must be refused");

        let target = root.join("symlink-target.json");
        std::fs::write(&target, json!({"seat": "sym-seat", "ended": false}).to_string()).unwrap();
        std::os::unix::fs::symlink(&target, recuts.join("sym-seat.json")).unwrap();
        assert!(read(&global, "sym-seat").is_none(), "symlinked switch record must be refused");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Bytes this thread has read so far (/proc/thread-self/io `rchar`), when it reads.
    fn thread_read_bytes() -> Option<u64> {
        let io = std::fs::read_to_string("/proc/thread-self/io").ok()?;
        io.lines().find_map(|l| l.strip_prefix("rchar:")).and_then(|v| v.trim().parse().ok())
    }

    /// Calls that launched nothing are forgotten at their result: the scan stays cached, and the next read takes only
    /// the bytes appended since.
    #[test]
    fn a_lead_sessions_background_scan_stays_cached_and_reads_only_what_was_appended() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("foldswitch-bgscan-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("lead.jsonl");
        let line = |rec: Value| format!("{rec}\n");
        let call = |id: &str, name: &str, input: Value, result: Value| {
            line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": result}))
        };
        let mut text = call("toolu_lane", "Agent", json!({"description": "a builder lane"}), json!({"isAsync": true, "status": "async_launched"}));
        let words = "x".repeat(100);
        for n in 0..20_000 {
            text.push_str(&call(&format!("toolu_{n:08}"), "Bash", json!({"description": format!("{n} {words}")}), json!({"stdout": "ok"})));
        }
        std::fs::write(&path, &text).unwrap();
        let first = running_background(&path, None, None).unwrap().unwrap();
        assert_eq!(first.iter().map(|r| r.what.as_str()).collect::<Vec<_>>(), vec!["a builder lane"]);
        let held = bg_scan_cache().lock().unwrap().entries.get(&path).map(|e| (e.bytes, e.offset));
        let (bytes, offset) = held.unwrap_or_else(|| panic!("a {} byte lead transcript's scan was not cached", text.len()));
        assert!(bytes < BG_SCAN_ENTRY_MAX_BYTES && offset == text.len() as u64, "{bytes} {offset}");

        let notice = "<task-notification>\n<task-id>x</task-id>\n<tool-use-id>toolu_lane</tool-use-id>\n<status>completed</status>\n<summary></summary>\n</task-notification>";
        let appended = line(json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": notice, "commandMode": "task-notification"}}));
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, appended.as_bytes()).unwrap();
        drop(f);
        let before = thread_read_bytes();
        let second = running_background(&path, None, None).unwrap().unwrap();
        let read = before.zip(thread_read_bytes()).map(|(a, b)| b - a);
        assert!(second.is_empty(), "{:?}", second.iter().map(|r| &r.what).collect::<Vec<_>>());
        if let Some(read) = read {
            eprintln!("bg scan: {} byte transcript, cached state {bytes} bytes, the read after a {} byte append took {read} bytes", text.len(), appended.len());
            assert!(read < appended.len() as u64 + 4096, "the second scan read {read} bytes of a {} byte transcript", text.len());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A result that launched nothing is read for its call ids alone, so what a scan decodes does not grow with them.
    #[test]
    fn a_first_scan_does_not_decode_the_tool_results_a_session_holds() {
        let root = std::env::temp_dir().join(format!("foldswitch-bgscan-decode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let decoded = |out: usize| {
            let path = root.join(format!("lead-{out}.jsonl"));
            let mut text = String::new();
            let agent = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_lane", "name": "Agent", "input": {"description": "a builder lane"}}]}});
            let started = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_lane", "content": "ok"}]}, "toolUseResult": {"isAsync": true, "status": "async_launched"}});
            text.push_str(&format!("{agent}\n{started}\n"));
            let body = "a \"quoted\" line of output\n".repeat(out);
            for n in 0..200 {
                let id = format!("toolu_{n:06}");
                let call = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": "ls"}}]}});
                let done = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": body}]}, "toolUseResult": {"stdout": body}});
                text.push_str(&format!("{call}\n{done}\n"));
            }
            std::fs::write(&path, &text).unwrap();
            let (from, at) = (DECODED.with(std::cell::Cell::get), std::time::Instant::now());
            let live = running_background(&path, None, None).unwrap().unwrap();
            let took = DECODED.with(std::cell::Cell::get) - from;
            eprintln!("METRIC bg scan: {} bytes, {took} decoded, {:.1} ms", text.len(), at.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(live.iter().map(|r| r.what.as_str()).collect::<Vec<_>>(), vec!["a builder lane"]);
            took
        };
        let (short, long) = (decoded(1), decoded(1000));
        assert!(long <= short + 4096, "a scan decoded {long} bytes over long tool results and {short} over short ones");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tool result read for its ids alone leaves the scan as the whole record does, for each shape a result takes.
    #[test]
    fn a_tool_result_read_for_its_ids_alone_leaves_the_scan_as_its_whole_record_does() {
        let text = |id: &str| json!({"type": "tool_result", "tool_use_id": id, "content": "ok \"tool_use_id\":\"c3\""});
        let lines = [
            json!({"type": "user", "message": {"content": [text("c1")]}, "toolUseResult": {"stdout": "x", "tool_use_id": "c4"}}),
            json!({"type": "user", "message": {"content": [text("c1"), {"type": "text", "text": "tool_use"}, text("c2")]}, "toolUseResult": [{"type": "text"}]}),
            json!({"type": "user", "message": {"content": [text("agent"), text("c2")]}, "toolUseResult": "Error: boom"}),
            json!({"type": "user", "message": {"content": [text("copied")]}}),
            json!({"type": "user", "message": {"content": [text("sent")]}, "toolUseResult": {"success": true}}),
            json!({"type": "user", "message": {"content": [text("sent")]}, "toolUseResult": {"success": false}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": null}, {"tool_use_id": ""}]}, "toolUseResult": {}}),
            json!({"type": "user", "message": {"content": "a person writes tool_use_id c1"}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": 7}]}, "toolUseResult": {}}),
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "new", "name": "Bash", "input": {"command": "ls"}}]}}),
            json!({"type": "attachment", "attachment": {"tool_use_id": "c1"}, "message": {"content": [text("c1")]}}),
            json!(["tool_use"]),
        ];
        let start = || {
            let mut s = BgScanState::default();
            for id in ["c1", "c2", "c3", "c4", "agent", "copied", "7"] {
                s.calls.insert(id.to_owned(), CallInfo { ignored: false, what: None });
            }
            s.launched.insert("agent".into(), "agent");
            s.state.insert("agent".into(), "ended");
            s.sends.insert("sent".into(), ("agent".into(), None));
            s.unresolved.push("copied".into());
            s.number = 9;
            s
        };
        for line in lines {
            let raw = line.to_string();
            assert_eq!(line_may_affect_bg(raw.as_bytes()), Affects::Calls, "{raw}");
            let (mut by_ids, mut whole) = (start(), start());
            by_ids.feed_line(raw.as_bytes(), 0);
            whole.number += 1;
            whole.feed_record(raw.as_bytes(), 0);
            let calls = |s: &BgScanState| s.calls.keys().cloned().collect::<Vec<_>>();
            assert_eq!(calls(&by_ids), calls(&whole), "{raw}");
            assert_eq!((by_ids.launched, by_ids.state, by_ids.sends, by_ids.send_hold, by_ids.order, by_ids.uncertain), (whole.launched, whole.state, whole.sends, whole.send_hold, whole.order, whole.uncertain), "{raw}");
        }
    }

    #[test]
    fn non_object_tool_results_are_pruned_so_mcp_and_error_heavy_sessions_stay_cached() {
        let root = std::env::temp_dir().join(format!("foldswitch-bgscan-nonobj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("lead-mcp.jsonl");
        let line = |rec: Value| format!("{rec}\n");
        let mut text = line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_lane", "name": "Agent", "input": {"description": "a builder lane"}}]}}))
            + &line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_lane", "content": "ok"}]}, "toolUseResult": {"isAsync": true, "status": "async_launched"}}));
        let words = "y".repeat(100);
        for n in 0..10_000 {
            let id = format!("toolu_mcp_{n:06}");
            text.push_str(&line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "mcp__example__read", "input": {"description": format!("{n} {words}")}}]}})));
            text.push_str(&line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": [{"type": "text", "text": "ok"}]})));
        }
        for n in 0..10_000 {
            let id = format!("toolu_err_{n:06}");
            text.push_str(&line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {"description": format!("{n} {words}")}}]}})));
            text.push_str(&line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "is_error": true, "content": "boom"}]}, "toolUseResult": "Error: boom"})));
        }
        // A pending tool_use whose tool_result has not been written yet must stay in `calls` until it arrives.
        text.push_str(&line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_pending", "name": "Agent", "input": {"description": "late subagent"}}]}})));
        std::fs::write(&path, &text).unwrap();

        let first = running_background(&path, None, None).unwrap().unwrap();
        assert_eq!(first.iter().map(|r| r.what.as_str()).collect::<Vec<_>>(), vec!["a builder lane"]);
        let held = bg_scan_cache().lock().unwrap().entries.get(&path).map(|e| (e.bytes, e.offset));
        let (bytes, offset) = held.unwrap_or_else(|| panic!("a {} byte MCP/error transcript's scan was not cached", text.len()));
        assert!(bytes < BG_SCAN_ENTRY_MAX_BYTES && offset == text.len() as u64, "{bytes} {offset}");

        // Now complete the first agent and deliver the async result for the previously pending tool_use.
        let notice = "<task-notification>\n<task-id>x</task-id>\n<tool-use-id>toolu_lane</tool-use-id>\n<status>completed</status>\n<summary></summary>\n</task-notification>";
        let appended = line(json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt": notice, "commandMode": "task-notification"}}))
            + &line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_pending", "content": "ok"}]}, "toolUseResult": {"isAsync": true, "status": "async_launched"}}));
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, appended.as_bytes()).unwrap();
        drop(f);
        let second = running_background(&path, None, None).unwrap().unwrap();
        assert_eq!(second.iter().map(|r| r.what.as_str()).collect::<Vec<_>>(), vec!["late subagent"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn helper_messaged_at(root: &Path, name: &str, msg_at: f64) -> PathBuf {
        let path = root.join(format!("{name}.jsonl"));
        let ts = |at: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(at as i64, 0).unwrap().format_utc_seconds();
        let line = |rec: Value| format!("{rec}\n");
        let launch_ts = ts(msg_at - 300.0);
        let msg_ts = ts(msg_at);
        let notice = "<task-notification>\n<task-id>aca3f1dc</task-id>\n<tool-use-id>toolu_h</tool-use-id>\n<status>completed</status>\n<summary>Agent \"helper\" finished</summary>\n</task-notification>";
        let text = line(json!({"timestamp": launch_ts, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_h", "name": "Agent", "input": {"description": "helper"}}]}}))
            + &line(json!({"timestamp": launch_ts, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_h", "content": "ok"}]}, "toolUseResult": {"isAsync": true, "status": "async_launched", "agentId": "aca3f1dc"}}))
            + &line(json!({"timestamp": ts(msg_at - 200.0), "type": "attachment", "attachment": {"type": "queued_command", "prompt": notice, "commandMode": "task-notification"}}))
            + &line(json!({"timestamp": msg_ts, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_msg", "name": "SendMessage", "input": {"to": "aca3f1dc", "message": "follow up"}}]}}))
            + &line(json!({"timestamp": msg_ts, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_msg", "content": "ok"}]}, "toolUseResult": {"success": true}}));
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn finished_helper_sent_message_long_ago_does_not_hold_restart() {
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let root = std::env::temp_dir().join(format!("foldswitch-14947-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = helper_messaged_at(&root, "done", now - 3600.0);
        let dead: Alive = &|a| Some(a != Some("aca3f1dc"));
        assert_eq!(running_background_with(&path, Some(dead), None, None).unwrap(), Some(Vec::new()),
            "helper that ended and never woke hours after SendMessage must not hold a restart");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: a working or freshly-messaged helper is cut during a lead restart.
    #[test]
    fn working_or_freshly_messaged_helper_still_holds_restart() {
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let root = std::env::temp_dir().join(format!("foldswitch-14947-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let old = helper_messaged_at(&root, "old", now - 3600.0);
        let fresh = helper_messaged_at(&root, "fresh", now - 30.0);
        let ids = |got: Option<Vec<Running>>| got.unwrap().into_iter().map(|r| r.id).collect::<Vec<_>>();
        let alive: Alive = &|a| Some(a == Some("aca3f1dc"));
        let unknown: Alive = &|_| None;
        let dead: Alive = &|_| Some(false);
        assert_eq!(ids(running_background_with(&old, Some(alive), None, None).unwrap()), ["toolu_h"], "census-live helper holds");
        assert_eq!(ids(running_background_with(&old, Some(unknown), None, None).unwrap()), ["toolu_h"], "unknown census fails safe and holds");
        assert_eq!(ids(running_background_with(&old, None, None, None).unwrap()), ["toolu_h"], "unbound census fails safe and holds");
        assert_eq!(ids(running_background_with(&fresh, Some(dead), None, None).unwrap()), ["toolu_h"], "2-minute grace after SendMessage holds even before log moves");
        let _ = std::fs::remove_dir_all(&root);
    }
}
