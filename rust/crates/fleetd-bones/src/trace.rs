
use crate::clock::{hold, Body, Ctx, Event, Outcome, Shared};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const US: f64 = 1_000_000.0;
const HOUR: f64 = 3600.0;
const PID_BASE: i64 = 1;
const LEAD: &str = "";
const SYNTHETIC: &str = "<synthetic>";
const SPAWN_TOOLS: [&str; 2] = ["Agent", "Task"];
const GRAIN: u64 = 1 << 20;
pub const DOC: &str = "a period as one Chrome Trace Event JSON document, from records that already exist, no text \
--since T [--until T] [--seat S ...] [--session SEAT=ID ...] [--json]";
const USAGE: &str = "usage: fleet q trace --since T [--until T] [--seat S ...] [--session SEAT=ID ...] [--json]";
/// Relative path under `chat_dir` where `fleetd-chat` appends one compact JSONL record per delivered chat row
/// (`fleetd_chat::delivery::delivery_log_path`).
const DELIVERY_REL: [&str; 3] = ["state", "delivery", "deliveries.jsonl"];
const DELIVERY_TAIL_MARGIN_S: f64 = 60.0;

/// {seat: [Claude session ids]}, read per call.
pub type Seats = Arc<dyn Fn() -> BTreeMap<String, Vec<String>> + Send + Sync>;
/// The Claude config homes, read per call.
pub type Homes = Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>;

/// What the resident binds; a source it does not bind is left out and the document's notes say so.
pub struct Sources {
    pub seats: Option<Seats>,
    pub homes: Option<Homes>,
    pub chat_dir: Option<PathBuf>,
    /// A seat's DM lane key (`dm-<key>`), duty 9's `seat_key`.
    pub lane: fn(&str) -> String,
}

/// The mounted view: the sources and this kernel's ring.
pub(crate) struct View {
    sources: Sources,
    shared: Arc<Shared>,
}

impl View {
    pub(crate) fn new(sources: Sources, shared: Arc<Shared>) -> View {
        View { sources, shared }
    }
}

impl Body for View {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let ring: Vec<Event> = hold(&self.shared.book).ring.iter().cloned().collect();
        let (lines, _rc) = serve(&self.sources, &ring, args, now());
        Some(lines)
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// A record opened for reading through duty 0's no-follow open.
fn open(path: &Path) -> std::io::Result<File> {
    fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), false)
}

fn us(at: f64) -> i64 {
    (at * US).round() as i64
}

fn epoch(stamp: &str) -> Option<f64> {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp).map(|t| t.as_unix_f64())
}

fn epoch_ts(at: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default()
}

fn parse_since(word: &str, now: f64) -> Option<f64> {
    let unit = match word.chars().last()? { 's' => 1.0, 'm' => 60.0, 'h' => HOUR, 'd' => 86400.0, _ => 0.0 };
    let head = &word[..word.len() - 1];
    if unit > 0.0 && !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        if let Ok(n) = head.parse::<f64>() {
            return Some(now - n * unit);
        }
    }
    word.parse::<f64>().ok().or_else(|| epoch(word))
}

#[derive(Clone)]
struct Req {
    mid: String,
    model: String,
    n: [u64; 5],
}

fn count(v: &Value) -> u64 {
    v.as_f64().filter(|f| *f > 0.0).map_or(0, |f| f as u64)
}

fn request_of(rec: &Value) -> Option<Req> {
    if rec["type"] != "assistant" {
        return None;
    }
    let msg = rec.get("message")?.as_object()?;
    let usage = msg.get("usage")?.as_object()?;
    let mid = msg.get("id")?.as_str().filter(|m| !m.is_empty())?;
    let model = msg.get("model")?.as_str().filter(|m| !m.is_empty() && *m != SYNTHETIC)?;
    epoch(rec["timestamp"].as_str()?)?;
    let write = count(&usage.get("cache_creation_input_tokens").cloned().unwrap_or_default());
    let w1 = usage.get("cache_creation").and_then(Value::as_object).map_or(0, |s| write.min(count(&s.get("ephemeral_1h_input_tokens").cloned().unwrap_or_default())));
    let num = |k: &str| count(usage.get(k).unwrap_or(&Value::Null));
    Some(Req { mid: mid.into(), model: model.into(), n: [num("input_tokens"), num("cache_read_input_tokens"), write - w1, w1, num("output_tokens")] })
}

struct Shape {
    at: f64,
    kind: String,
    request: Option<Req>,
    tools: Vec<(String, String)>,
    results: Vec<(String, bool)>,
    agent: Option<String>,
    turn_ms: Option<f64>,
    origin: Option<String>,
    hook: Option<String>,
    queue: Option<String>,
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn shape_of(rec: &Value) -> Option<Shape> {
    let at = epoch(rec.get("timestamp")?.as_str()?)?;
    let kind = rec["type"].as_str().unwrap_or_default().to_owned();
    let mut out = Shape { at, kind, request: request_of(rec), tools: vec![], results: vec![], agent: None, turn_ms: None, origin: None, hook: None, queue: None };
    for block in rec["message"]["content"].as_array().into_iter().flatten() {
        match (block["type"].as_str(), block["id"].as_str(), block["tool_use_id"].as_str()) {
            (Some("tool_use"), Some(id), _) => out.tools.push((id.into(), cut(block["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("?"), 64))),
            (Some("tool_result"), _, Some(id)) => out.results.push((id.into(), block["is_error"].as_bool().unwrap_or(false))),
            _ => {}
        }
    }
    out.agent = rec["toolUseResult"]["agentId"].as_str().map(str::to_owned);
    if out.kind == "user" {
        out.origin = rec["origin"]["kind"].as_str().map(|k| cut(k, 32));
    }
    if out.kind == "system" && rec["subtype"] == "turn_duration" {
        out.turn_ms = rec["durationMs"].as_f64();
    }
    if out.kind == "attachment" && rec["attachment"]["type"] == "hook_additional_context" {
        out.hook = Some(cut(rec["attachment"]["hookEvent"].as_str().filter(|h| !h.is_empty()).unwrap_or("?"), 32));
    }
    if out.kind == "queue-operation" {
        out.queue = rec["operation"].as_str().map(|o| cut(o, 16));
    }
    Some(out)
}

fn stamp_of(raw: &[u8]) -> Option<f64> {
    let head = String::from_utf8_lossy(&raw[..raw.len().min(4096)]).into_owned();
    let rest = &head[head.find("\"timestamp\":")? + 12..];
    let rest = rest.trim_start().strip_prefix('"')?;
    let stamp = &rest[..rest.find('"')?];
    (10..=40).contains(&stamp.len()).then(|| epoch(stamp)).flatten()
}

fn first_ts_after(fh: &mut BufReader<File>, offset: u64) -> Option<f64> {
    fh.seek(SeekFrom::Start(offset)).ok()?;
    let mut raw = Vec::new();
    if offset > 0 {
        fh.read_until(b'\n', &mut raw).ok()?;
    }
    for _ in 0..64 {
        raw.clear();
        let n = fh.read_until(b'\n', &mut raw).ok()?;
        if n == 0 || !raw.ends_with(b"\n") {
            return None;
        }
        if let Some(at) = stamp_of(&raw) {
            return Some(at);
        }
    }
    None
}

fn seek(path: &Path, since: f64) -> u64 {
    let Ok(file) = open(path) else { return 0 };
    let size = file.metadata().map_or(0, |m| m.len());
    if size <= GRAIN {
        return 0;
    }
    let mut fh = BufReader::new(file);
    let (mut lo, mut hi) = (0, size);
    while hi - lo > GRAIN {
        let mid = (lo + hi) / 2;
        match first_ts_after(&mut fh, mid) {
            Some(at) if at < since => lo = mid,
            _ => hi = mid,
        }
    }
    if lo == 0 || fh.seek(SeekFrom::Start(lo)).is_err() {
        return 0;
    }
    let mut skip = Vec::new();
    lo + fh.read_until(b'\n', &mut skip).map_or(0, |n| n as u64)
}

fn shapes(path: &Path, t0: f64, t1: f64, failures: &mut Vec<String>) -> Vec<Shape> {
    let (lo, hi) = (t0 - HOUR, t1 + HOUR);
    let mut out = Vec::new();
    let mut fh = match open(path) {
        Ok(f) => BufReader::new(f),
        Err(e) => {
            failures.push(format!("{}: {e}", path.display()));
            return out;
        }
    };
    let file_len = fh.get_ref().metadata().map_or(0, |m| m.len());
    let start_off = seek(path, lo);
    if fh.seek(SeekFrom::Start(start_off)).is_err() {
        return out;
    }
    let mut pos = start_off;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match fh.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) if !raw.ends_with(b"\n") => break,
            Ok(n) => {
                pos += n as u64;
            }
        }
        match stamp_of(&raw) {
            Some(at) if at > hi => break,
            Some(at) if at < lo => continue,
            _ => {}
        }
        let Ok(rec) = serde_json::from_slice::<Value>(&raw) else { continue };
        if let Some(shape) = shape_of(&rec).filter(|s| (lo..=hi).contains(&s.at)) {
            out.push(shape);
        }
    }
    if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES && pos > start_off {
        fleetd_infra::fs::fadvise_dontneed_range(fh.get_ref(), start_off, pos - start_off);
    }
    drop(fh);
    out
}

fn dirs(dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let mut out: Vec<(String, PathBuf, bool)> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path(), e.file_type().is_ok_and(|t| t.is_dir())))
        .collect();
    out.sort();
    out
}

fn session_files(homes: &[PathBuf], want: &BTreeSet<&str>) -> Vec<(PathBuf, String, String, Option<String>)> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for home in homes {
        if let Ok(real) = std::fs::canonicalize(home.join("projects")) {
            if real.is_dir() && !roots.contains(&real) {
                roots.push(real);
            }
        }
    }
    let mut out = Vec::new();
    for root in roots {
        for (_, project, _) in dirs(&root).into_iter().filter(|d| d.2) {
            for (name, path, is_dir) in dirs(&project) {
                if let Some(session) = name.strip_suffix(".jsonl").filter(|s| want.contains(s)) {
                    out.push((path, session.to_owned(), LEAD.to_owned(), None));
                } else if is_dir && name != "memory" && want.contains(name.as_str()) {
                    for (file, sub, _) in dirs(&path.join("subagents")) {
                        let Some(agent) = file.strip_prefix("agent-").and_then(|a| a.strip_suffix(".jsonl")) else { continue };
                        let meta = fleetd_infra::fs::read_no_follow(&sub.with_extension("meta.json"), 65536, false).ok()
                            .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
                            .and_then(|d| d["agentType"].as_str().map(str::to_owned));
                        out.push((sub, name.clone(), agent.to_owned(), meta));
                    }
                }
            }
        }
    }
    out
}

#[derive(Default)]
struct Trace {
    events: Vec<Value>,
    pids: HashMap<String, i64>,
    tids: HashMap<(String, String), i64>,
    flow_id: i64,
    counts: Map<String, Value>,
    edges: Map<String, Value>,
}

fn bump(map: &mut Map<String, Value>, kind: &str) {
    let n = map.get(kind).and_then(Value::as_u64).unwrap_or(0);
    map.insert(kind.into(), json!(n + 1));
}

impl Trace {
    fn pid(&mut self, seat: &str) -> i64 {
        if let Some(pid) = self.pids.get(seat) {
            return *pid;
        }
        let pid = PID_BASE + self.pids.len() as i64;
        self.pids.insert(seat.into(), pid);
        self.events.push(json!({"ph": "M", "name": "process_name", "pid": pid, "tid": 0, "args": {"name": seat}}));
        pid
    }

    fn tid(&mut self, seat: &str, line: &str, label: &str) -> (i64, i64) {
        let pid = self.pid(seat);
        let key = (seat.to_owned(), line.to_owned());
        if let Some(tid) = self.tids.get(&key) {
            return (pid, *tid);
        }
        let tid = self.tids.len() as i64 + 1;
        self.tids.insert(key, tid);
        self.events.push(json!({"ph": "M", "name": "thread_name", "pid": pid, "tid": tid, "args": {"name": label}}));
        (pid, tid)
    }

    fn add(&mut self, kind: &str, ev: Value) {
        bump(&mut self.counts, kind);
        self.events.push(ev);
    }

    /// A flow arrow from (pid, tid, at) to (pid, tid, at).
    fn flow(&mut self, kind: &str, src: (i64, i64, f64), dst: (i64, i64, f64)) {
        self.flow_args(kind, src, dst, None);
    }

    /// A flow arrow carrying structured id/metadata args (never message text).
    fn flow_args(&mut self, kind: &str, src: (i64, i64, f64), dst: (i64, i64, f64), args: Option<Value>) {
        self.flow_id += 1;
        bump(&mut self.edges, kind);
        for (ph, (pid, tid, at)) in [("s", src), ("f", dst)] {
            let mut ev = json!({"ph": ph, "name": kind, "cat": "edge", "id": self.flow_id, "pid": pid, "tid": tid, "ts": us(at)});
            if ph == "f" {
                ev["bp"] = json!("e");
            }
            if let Some(a) = &args {
                ev["args"] = a.clone();
            }
            self.events.push(ev);
        }
    }

    fn document(self, t0: f64, t1: f64, notes: Vec<String>) -> Value {
        json!({"traceEvents": self.events, "displayTimeUnit": "ms",
               "otherData": {"from": epoch_ts(t0), "until": epoch_ts(t1), "events": self.counts, "edges": self.edges,
                             "notes": notes, "made_by": "fleetd-bones trace"}})
    }
}

struct Line {
    pid: i64,
    tid: i64,
    requests: Vec<(f64, f64)>,
    spawns: Vec<(String, &'static str, f64)>,
}

#[allow(clippy::too_many_arguments)]
fn draw_line(tr: &mut Trace, seat: &str, session: &str, agent: &str, kind: Option<&str>, shapes: &[Shape], (t0, t1): (f64, f64),
             seen: &mut (BTreeSet<String>, BTreeSet<String>)) -> Line {
    let label = if agent == LEAD { format!("lead {}", cut(session, 8)) } else { format!("agent {} {}", cut(agent, 8), kind.unwrap_or("-")) };
    let line = format!("{session}\u{0}{agent}");
    let (pid, tid) = tr.tid(seat, &line, &label);
    let (_, turns) = tr.tid(seat, &format!("{line}\u{0}turns"), &format!("{label} turns"));
    let mut out = Line { pid, tid, requests: vec![], spawns: vec![] };
    let (mut open, mut last_input, mut msgs) = (HashMap::new(), None::<f64>, Vec::<(f64, f64, Req)>::new());
    for sh in shapes {
        let at = sh.at;
        if let Some(req) = &sh.request {
            match msgs.iter_mut().find(|m| m.2.mid == req.mid) {
                Some(held) => held.1 = held.1.max(at),
                None => msgs.push((last_input.unwrap_or(at), at, req.clone())),
            }
        } else if ["user", "attachment", "system"].contains(&sh.kind.as_str()) {
            last_input = Some(at);
        }
        for (id, name) in &sh.tools {
            open.entry(id.clone()).or_insert((at, name.clone()));
        }
        for (id, is_error) in &sh.results {
            let Some((began, name)) = open.remove(id) else { continue };
            if !seen.1.insert(id.clone()) {
                continue;
            }
            if began <= t1 && at >= t0 {
                tr.add("tool call", json!({"ph": "b", "name": name, "cat": "tool", "id": id, "pid": pid, "tid": tid, "ts": us(began),
                                           "args": {"tool_use_id": id, "error": is_error}}));
                tr.events.push(json!({"ph": "e", "name": name, "cat": "tool", "id": id, "pid": pid, "tid": tid, "ts": us(at).max(us(began) + 1)}));
            }
            if let Some(agent) = &sh.agent {
                out.spawns.push((agent.clone(), if SPAWN_TOOLS.contains(&name.as_str()) { "spawn" } else { "message" }, began));
            }
        }
        if let Some(ms) = sh.turn_ms.filter(|ms| at >= t0 && at - ms / 1000.0 <= t1) {
            tr.add("turn", json!({"ph": "X", "name": "turn", "cat": "turn", "pid": pid, "tid": turns, "ts": us(at - ms / 1000.0),
                                  "dur": ((ms * 1000.0) as i64).max(1)}));
        }
        if (t0..=t1).contains(&at) {
            for (kind, cat, word, what) in [("hook", "hook", "hook context ", &sh.hook), ("queue", "queue", "queue ", &sh.queue), ("turn origin", "turn", "input ", &sh.origin)] {
                if let Some(what) = what {
                    tr.add(kind, json!({"ph": "i", "s": "t", "name": format!("{word}{what}"), "cat": cat, "pid": pid, "tid": turns, "ts": us(at)}));
                }
            }
        }
    }
    msgs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut prior: Option<f64> = None;
    for (mut start, end, req) in msgs {
        if end < t0 || start > t1 || !seen.0.insert(req.mid.clone()) {
            continue;
        }
        if let Some(p) = prior.filter(|p| start < *p) {
            start = p.min(end);
        }
        prior = Some(end);
        let [unc, read, w5, w1, outp] = req.n;
        let ctx = unc + read + w5 + w1;
        tr.add("request", json!({"ph": "X", "name": format!("request {}", req.model), "cat": "request", "pid": pid, "tid": tid,
            "ts": us(start), "dur": (us(end) - us(start)).max(1),
            "args": {"model": req.model, "uncached": unc, "cached_read": read, "cache_write_5m": w5, "cache_write_1h": w1, "output": outp, "context": ctx}}));
        tr.add("context", json!({"ph": "C", "name": format!("context {label}"), "pid": pid, "tid": tid, "ts": us(end),
                                 "args": {"context": ctx, "cached_read": read}}));
        out.requests.push((start, end));
    }
    out
}

fn inside((start, end): (f64, f64), at: f64) -> f64 {
    let pad = 0.0005_f64.min((end - start) / 2.0);
    at.max(start + pad).min(end - pad)
}

fn commit_key(row: &Value) -> Option<f64> {
    match row["ksig"]["at"].as_i64().filter(|at| *at > 0) {
        Some(at) => Some(at as f64),
        None => row["ts"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_utc_seconds).map(|t| t.as_unix_f64() * 1e9),
    }
}

fn tail_rows(path: &Path, t0: f64, t1: f64) -> Vec<(f64, Value)> {
    let Ok(mut fh) = open(path) else { return vec![] };
    let Ok(meta) = fh.metadata() else { return vec![] };
    let fresh = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).is_some_and(|m| m.as_secs_f64() >= t0);
    if meta.len() == 0 || !fresh {
        return vec![];
    }
    let (mut end, mut data) = (meta.len(), Vec::new());
    while end > 0 {
        let start = end.saturating_sub(GRAIN);
        let mut chunk = vec![0; (end - start) as usize];
        if fh.seek(SeekFrom::Start(start)).is_err() || fh.read_exact(&mut chunk).is_err() {
            return vec![];
        }
        chunk.extend_from_slice(&data);
        data = chunk;
        end = start;
        let head = if start > 0 { data.iter().position(|b| *b == b'\n').map_or(&data[..], |i| &data[i + 1..]) } else { &data[..] };
        let first = head.split(|b| *b == b'\n').next().unwrap_or_default();
        let older = serde_json::from_slice::<Value>(first).ok().and_then(|r| commit_key(&r)).is_some_and(|k| k < t0 * 1e9);
        if start == 0 || older {
            data = head.to_vec();
            break;
        }
    }
    data.split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice::<Value>(l).ok())
        .filter_map(|row| commit_key(&row).filter(|k| (t0 * 1e9..=t1 * 1e9).contains(k)).map(|k| (k, row)))
        .collect()
}

fn chat_rows(chat_dir: &Path, seats: &[&str], lane: fn(&str) -> String, t0: f64, t1: f64) -> Vec<(String, String, f64, Value, &'static str)> {
    let lanes: HashMap<String, &str> = seats.iter().map(|s| (format!("dm-{}", lane(s)), *s)).collect();
    let mut files = Vec::new();
    for (folder, prefix) in [(chat_dir.to_path_buf(), ""), (chat_dir.join("dm"), "dm-")] {
        for (name, path, _) in dirs(&folder) {
            let Some(stem) = name.strip_suffix(".jsonl") else { continue };
            files.push((path, if prefix.is_empty() || stem.starts_with("dm-") { stem.to_owned() } else { format!("dm-{stem}") }));
        }
    }
    let mut out = Vec::new();
    for (path, room) in files {
        let mine = lanes.get(&room).or_else(|| lanes.get(&format!("dm-{room}"))).copied();
        for (key, row) in tail_rows(&path, t0, t1) {
            let named: BTreeSet<&str> = row["addressees"].as_array().into_iter().flatten().filter_map(|a| a["canonical"].as_str()).collect();
            for &seat in seats {
                let why = if row["from"].as_str() == Some(seat) { "from" } else if mine == Some(seat) { "dm" } else if named.contains(seat) { "addressed" } else { continue };
                out.push((seat.to_string(), room.clone(), key, row.clone(), why));
            }
        }
    }
    out
}

/// One per-delivery record appended by `fleetd-chat` when a chat row reaches a session.
struct DeliveryRec {
    row_id: String,
    session_id: String,
    seat: String,
    room: String,
    at: f64,
    ts_raw: String,
    path: String,
}

fn delivery_ts(v: &Value) -> Option<(f64, String)> {
    match v {
        Value::String(s) => epoch(s).map(|at| (at, s.clone())),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f > 0.0).map(|raw| {
            let at = if raw >= 1e12 { raw / 1000.0 } else { raw };
            (at, epoch_ts(at))
        }),
        _ => None,
    }
}

fn parse_delivery_rec(raw: &[u8]) -> Option<DeliveryRec> {
    let v = serde_json::from_slice::<Value>(raw).ok()?;
    let row_id = v.get("row_id").or_else(|| v.get("row")).and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let seat = v.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let (at, ts_raw) = delivery_ts(v.get("ts")?)?;
    let session_id = v.get("session_id").or_else(|| v.get("session")).and_then(Value::as_str).unwrap_or_default();
    let room = v.get("room").and_then(Value::as_str).unwrap_or_default();
    let path = v.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("unknown");
    Some(DeliveryRec {
        row_id: cut(row_id, 128),
        session_id: cut(session_id, 128),
        seat: cut(seat, 128),
        room: cut(room, 128),
        at,
        ts_raw: cut(&ts_raw, 40),
        path: cut(path, 32),
    })
}

/// Delivery records in `[t0, t1]` read backwards from EOF in `GRAIN` chunks (like `tail_rows`).
fn tail_deliveries(chat_dir: &Path, t0: f64, t1: f64) -> Result<Vec<DeliveryRec>, String> {
    let path = DELIVERY_REL.iter().fold(chat_dir.to_path_buf(), |p, part| p.join(part));
    let mut fh = match open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let Ok(meta) = fh.metadata() else { return Ok(vec![]) };
    let fresh = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).is_some_and(|m| m.as_secs_f64() >= t0);
    if meta.len() == 0 || !fresh {
        return Ok(vec![]);
    }
    let cutoff = t0 - DELIVERY_TAIL_MARGIN_S;
    let (mut end, mut data) = (meta.len(), Vec::new());
    while end > 0 {
        let start = end.saturating_sub(GRAIN);
        let mut chunk = vec![0; (end - start) as usize];
        if fh.seek(SeekFrom::Start(start)).is_err() || fh.read_exact(&mut chunk).is_err() {
            return Ok(vec![]);
        }
        chunk.extend_from_slice(&data);
        data = chunk;
        end = start;
        let head = if start > 0 { data.iter().position(|b| *b == b'\n').map_or(&data[..], |i| &data[i + 1..]) } else { &data[..] };
        let first = head.split(|b| *b == b'\n').next().unwrap_or_default();
        let older = parse_delivery_rec(first).is_some_and(|r| r.at < cutoff);
        if start == 0 || older {
            data = head.to_vec();
            break;
        }
    }
    Ok(data
        .split(|b| *b == b'\n')
        .filter_map(parse_delivery_rec)
        .filter(|rec| (t0..=t1).contains(&rec.at))
        .collect())
}

/// The chat directory a trace reads, with the lane-naming function its rows are labelled by.
type ChatSource<'a> = Option<(&'a Path, fn(&str) -> String)>;

fn build(t0: f64, t1: f64, (seats, explicit_seats): (&BTreeMap<String, Vec<String>>, &BTreeSet<String>), homes: &[PathBuf], chat: ChatSource<'_>, ring: &[Event]) -> Value {
    let mut tr = Trace::default();
    let mut notes = Vec::new();
    let by_session: HashMap<&str, &str> = seats.iter().flat_map(|(seat, ids)| ids.iter().map(move |s| (s.as_str(), seat.as_str()))).collect();
    let mut files = session_files(homes, &by_session.keys().copied().collect::<BTreeSet<&str>>());
    files.sort_by(|a, b| (a.2 != LEAD, &a.0).cmp(&(b.2 != LEAD, &b.0)));
    let (mut seen, mut failures) = ((BTreeSet::new(), BTreeSet::new()), Vec::new());
    let mut lines: BTreeMap<(String, String), Line> = BTreeMap::new();
    for (path, session, agent, kind) in &files {
        if lines.contains_key(&(session.clone(), agent.clone())) {
            continue;
        }
        let got = shapes(path, t0, t1, &mut failures);
        let line = draw_line(&mut tr, by_session[session.as_str()], session, agent, kind.as_deref(), &got, (t0, t1), &mut seen);
        lines.insert((session.clone(), agent.clone()), line);
    }
    // The edges between lines: an agent's spawn (its parent's call to its first request) and its stop.
    for ((session, agent), got) in &lines {
        let Some(parent) = lines.get(&(session.clone(), LEAD.to_owned())).filter(|_| agent != LEAD) else { continue };
        for (named, kind, called) in &parent.spawns {
            let issued = parent.requests.iter().filter(|r| r.1 <= called + 0.001).max_by(|a, b| a.1.total_cmp(&b.1));
            let next = got.requests.iter().filter(|r| named == agent && r.0 >= *called).min_by(|a, b| a.0.total_cmp(&b.0));
            if let (Some(i), Some(n)) = (issued, next) {
                tr.flow(kind, (parent.pid, parent.tid, inside(*i, i.1)), (got.pid, got.tid, inside(*n, n.0)));
            }
        }
        let last = got.requests.iter().max_by(|a, b| a.1.total_cmp(&b.1));
        let next = last.and_then(|l| parent.requests.iter().filter(|r| r.0 >= l.1).min_by(|a, b| a.0.total_cmp(&b.0)));
        if let (Some(l), Some(n)) = (last, next.filter(|_| last.is_some_and(|l| l.1 < t1))) {
            tr.flow("agent stop", (got.pid, got.tid, inside(*l, l.1)), (parent.pid, parent.tid, inside(*n, n.0)));
        }
    }
    if let Some((dir, lane)) = chat {
        let raw_deliveries = match tail_deliveries(dir, t0, t1) {
            Ok(recs) => recs,
            Err(why) => {
                notes.push(format!("delivery log read failure: {why}"));
                vec![]
            }
        };
        let deliveries: Vec<DeliveryRec> = raw_deliveries
            .into_iter()
            .filter(|rec| explicit_seats.is_empty() || explicit_seats.contains(&rec.seat))
            .collect();
        let mut seat_names: BTreeSet<&str> = seats.keys().map(String::as_str).collect();
        for rec in &deliveries {
            seat_names.insert(rec.seat.as_str());
        }
        let names: Vec<&str> = seat_names.into_iter().collect();
        let mut seat_row_anchor: HashMap<(String, String), (i64, i64, f64)> = HashMap::new();
        let mut any_row_anchor: HashMap<String, (i64, i64, f64)> = HashMap::new();
        for (seat, room, key, row, why) in chat_rows(dir, &names, lane, t0, t1) {
            let (pid, tid) = tr.tid(&seat, "chat", "chat rows");
            let bytes = row["text"].as_str().map_or(0, str::len);
            let at = key / 1e9;
            if let Some(rid) = row["id"].as_str().filter(|s| !s.is_empty()) {
                seat_row_anchor.entry((seat.clone(), rid.to_owned())).or_insert((pid, tid, at));
                if why == "from" {
                    any_row_anchor.insert(rid.to_owned(), (pid, tid, at));
                } else {
                    any_row_anchor.entry(rid.to_owned()).or_insert((pid, tid, at));
                }
            }
            tr.add("row", json!({"ph": "i", "s": "t", "name": format!("row {why}"), "cat": "chat", "pid": pid, "tid": tid,
                                 "ts": us(at), "args": {"room": room, "id": row["id"], "from": row["from"], "bytes": bytes}}));
        }
        for rec in deliveries {
            let src = seat_row_anchor
                .get(&(rec.seat.clone(), rec.row_id.clone()))
                .or_else(|| any_row_anchor.get(&rec.row_id))
                .map(|&(pid, tid, at)| (pid, tid, at.min(rec.at)))
                .unwrap_or_else(|| {
                    let (pid, tid) = tr.tid(&rec.seat, "chat", "chat rows");
                    (pid, tid, rec.at)
                });
            let (dst_pid, dst_tid) = if !rec.session_id.is_empty() {
                lines
                    .get(&(rec.session_id.clone(), LEAD.to_owned()))
                    .map(|l| (l.pid, l.tid))
                    .unwrap_or_else(|| {
                        tr.tid(&rec.seat, &format!("{}\u{0}{LEAD}", rec.session_id), &format!("lead {}", cut(&rec.session_id, 8)))
                    })
            } else {
                tr.tid(&rec.seat, "session", "session")
            };
            let mut args = json!({
                "row_id": rec.row_id,
                "session_id": rec.session_id,
                "path": rec.path,
                "ts": rec.ts_raw,
            });
            if !rec.room.is_empty() {
                args["room"] = json!(rec.room);
            }
            tr.flow_args("delivery", src, (dst_pid, dst_tid, rec.at), Some(args));
        }
    }
    if let Some(first) = failures.first() {
        notes.push(format!("{} transcript read failure(s): {first}", failures.len()));
    }
    for ev in ring {
        let at = ev.at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        if (t0..=t1).contains(&at) {
            let (pid, tid) = tr.tid("bones", "ring", "bones ring");
            tr.add("bones", json!({"ph": "i", "s": "t", "name": ev.etype, "cat": "bones", "pid": pid, "tid": tid, "ts": us(at),
                                   "args": {"seq": ev.seq, "key": cut(&ev.key, 120), "source": ev.source}}));
        }
    }
    if ring.is_empty() {
        notes.push("no bones event: the ring is the live resident's memory, bounded (bones.ring_events), and an export outside it carries none".into());
    }
    tr.document(t0, t1, notes)
}

fn flags<'a>(args: &'a [String], name: &str) -> Vec<&'a str> {
    args.windows(2).filter(|w| w[0] == name).map(|w| w[1].as_str()).collect()
}

pub(crate) fn serve(sources: &Sources, ring: &[Event], args: &[String], now: f64) -> (Vec<String>, i32) {
    let Some(since) = flags(args, "--since").first().copied() else {
        return (vec![format!("fleet q trace: --since is required ({USAGE})")], 2);
    };
    let t0 = parse_since(since, now);
    let t1 = flags(args, "--until").first().map_or(Some(now), |u| parse_since(u, now));
    let (Some(t0), Some(t1)) = (t0, t1.filter(|t1| t0.is_some_and(|t0| *t1 > t0))) else {
        return (vec!["fleet q trace: --since/--until take 6h, 90m, an epoch or an ISO stamp, since before until".into()], 2);
    };
    let mut seats = sources.seats.as_ref().map(|f| f()).unwrap_or_default();
    let mut explicit_seats = BTreeSet::new();
    for seat in flags(args, "--seat") {
        seats.entry(seat.to_owned()).or_default();
        explicit_seats.insert(seat.to_owned());
    }
    for pair in flags(args, "--session") {
        let (seat, sid) = pair.split_once('=').unwrap_or((pair, ""));
        let ids = seats.entry(seat.to_owned()).or_default();
        if !sid.is_empty() && !ids.iter().any(|s| s == sid) {
            ids.push(sid.to_owned());
        }
    }
    let homes = sources.homes.as_ref().map(|f| f()).unwrap_or_default();
    let doc = build(t0, t1, (&seats, &explicit_seats), &homes, sources.chat_dir.as_deref().map(|d| (d, sources.lane)), ring);
    if args.iter().any(|a| a == "--json") {
        return (vec![doc.to_string()], 0);
    }
    let other = &doc["otherData"];
    let edges: u64 = other["edges"].as_object().map_or(0, |e| e.values().filter_map(Value::as_u64).sum());
    (vec![format!("trace {}..{}: {} events ({}), {edges} edges ({})", other["from"].as_str().unwrap_or_default(),
                  other["until"].as_str().unwrap_or_default(), doc["traceEvents"].as_array().map_or(0, Vec::len), other["events"], other["edges"])], 0)
}
