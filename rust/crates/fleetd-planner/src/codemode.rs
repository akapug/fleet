//! `fleet q code-mode`: whether a seat's Claude session really runs in Code Mode, read from the session's own records,
//! and its requests and dollars per turn around its first Code Mode request. Ported from gen3 fleetd/codemode.py (read at
//! gen3 7f732aa2), with the transcript reads it borrowed: fleetd/agentcost.py `epoch`, `request_of`, `seek`, `roots` and
//! fleetd/costplan.py `claude_paths`, `request_usd`.
//!
//! THE CLASS IT CURES (gen3 11-21): the leads were listed in seatconfig.code_mode_seats and none ran in Code Mode. Claude
//! Code keeps a RESUMED session in the mode it ran in, so the env word is no evidence: only the session's rows are. A request
//! is a Code Mode request when any record of its message id holds a REPL or Eval tool_use; a `{"type":"repl-mode"}` row
//! marks the mode, and the resume notice (OFF_NOTE) pins a session off. A fold's notice ("This session is a fold of <id>")
//! names its source, whose records the fold collapsed. The source chain is read too: real usage takes precedence over a
//! fold's estimate, even where Gen3's discovery order let the estimate win. The first repl-mode row, else the first Code
//! Mode request, splits the seat's records into
//! BEFORE and AFTER arms; a turn ends at a request whose stop_reason is not tool_use. Only type, time, message id, model,
//! usage, stop_reason and tool_use names are read, never text; nothing is written.
//!
//! What changed from gen3 (ledger/divergences.jsonl, owner_ack open):
//! - O(change): each transcript keeps a cursor (its identity and head bytes, the offset read to, its per-message fold); a
//!   call checks the head and reads appended bytes; a new identity, shrink past the cursor or changed head restarts the
//!   read. Gen3 re-read the whole window twice (fold notices, then requests). In-window notices establish lineage;
//!   sibling precedence still uses notice time and fold id.
//! - A request that stopped for tools but kept no tool_use block (a fold collapsed it) has UNREAD calls: calls per request
//!   counts only requests whose calls were read, and the line names the unread ones (gen3 counted them as 0).
//! - A seat's sessions are its record's own and the census's live ones (gen3 also took the agent-cost fold's held map,
//!   which comes with agentcost's port). gen3's session-scoped read for the fold proof (seats/fold.py) is duty 2's.

use crate::settings::Settings;
use crate::tokencost;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The tools a Code Mode script runs in (Claude Code 2.1.330: Eo="REPL", _Z="Eval").
pub const REPL_TOOLS: [&str; 2] = ["REPL", "Eval"];
/// The informational row a resumed session gets when Code Mode is on but the session is pinned to the ordinary tools.
pub const OFF_NOTE: &str = "isn't using it, so it continues with the ordinary tools";
const FOLD_OF: &str = "is a fold of ";
/// The row a fold of a listed seat ends with, which starts the resumed copy in Code Mode.
const MODE_ROW: &str = r#"{"type":"repl-mode","replMode":true}"#;
const SYNTHETIC: &str = "<synthetic>";
const HOUR: f64 = 3600.0;
const MAX_CURSORS: usize = 256;
pub const DOC: &str = "each code-mode seat's real mode from its own transcript (ON, OFF: pinned by a resume, NONE) and its \
requests and dollars per turn before and after its first Code Mode request [--seat S] [--session ID] [--hours N] \
[--lookback N] [--json]";

/// Each seat's Claude sessions and the config home its record names (duty 2's register and census, bound by the front).
pub type Seats = Arc<dyn Fn() -> BTreeMap<String, (BTreeSet<String>, Option<String>)> + Send + Sync>;

/// One request: its message id's LAST record's usage and stop, whether any record of the id ran REPL/Eval, and its tool
/// calls (None: it stopped for tools and no tool_use block of it was kept).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    pub at: f64,
    pub model: String,
    pub unc: u64,
    pub read: u64,
    pub w5: u64,
    pub w1: u64,
    pub out: u64,
    pub stop: Option<String>,
    pub repl: bool,
    pub calls: Option<usize>,
}

impl Request {
    fn prompt(&self) -> u64 {
        self.unc + self.read + self.w5 + self.w1
    }
}

/// A mode word: at, on (a repl-mode row) or off (the resume notice or a replMode:false row), and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub at: f64,
    pub on: bool,
    pub why: &'static str,
}

/// The read's limits, every one a setting.
pub(crate) struct Knobs {
    slack: f64,
    grain: u64,
    probe_lines: usize,
    chunk: usize,
    idle: f64,
    head: usize,
}

impl Knobs {
    pub(crate) fn of(s: &Settings) -> Knobs {
        let n = |k: &str| s.number(k).unwrap_or_default().max(0.0);
        Knobs { slack: n("codemode.slack_s"), grain: n("codemode.seek_grain_bytes") as u64,
                probe_lines: n("codemode.seek_probe_lines") as usize, chunk: (n("codemode.read_chunk_bytes") as usize).max(1),
                idle: n("codemode.cursor_idle_s"), head: n("codemode.head_bytes") as usize }
    }
}

/// An ISO-8601 stamp -> UTC epoch seconds (gen3 agentcost.epoch).
fn epoch(stamp: &str) -> Option<f64> {
    UtcTimestamp::parse_iso_utc(stamp).map(UtcTimestamp::as_unix_f64)
}

pub(crate) fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The `"timestamp": "..."` of a raw line without parsing it (gen3 agentcost._TS: 10 to 40 characters).
fn stamp_of(raw: &[u8]) -> Option<f64> {
    let rest = &raw[find(raw, b"\"timestamp\":")? + 12..];
    let rest = &rest[rest.iter().position(|b| !b.is_ascii_whitespace())?..];
    let body = rest.strip_prefix(b"\"")?;
    let end = body.iter().position(|&b| b == b'"')?;
    (10..=40).contains(&end).then(|| std::str::from_utf8(&body[..end]).ok().and_then(epoch)).flatten()
}

/// (message id, request) of one transcript record, or None: gen3 agentcost.request_of (an assistant record with a usage,
/// an id, a time and a model that is not Claude Code's own <synthetic>).
pub(crate) fn request_of(rec: &Value) -> Option<(String, Request)> {
    if rec.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let msg = rec.get("message")?;
    let usage = msg.get("usage").filter(|u| u.is_object())?;
    let mid = msg.get("id")?.as_str().filter(|m| !m.is_empty())?;
    let at = rec.get("timestamp").and_then(Value::as_str).and_then(epoch)?;
    let model = msg.get("model")?.as_str().filter(|m| !m.is_empty() && *m != SYNTHETIC)?;
    let int = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|n| *n > 0.0).map_or(0, |n| n as u64);
    let write = int(usage.get("cache_creation_input_tokens"));
    let w1 = usage.get("cache_creation").filter(|c| c.is_object())
        .map_or(0, |c| write.min(int(c.get("ephemeral_1h_input_tokens"))));
    let req = Request { at, model: model.to_owned(), unc: int(usage.get("input_tokens")),
                        read: int(usage.get("cache_read_input_tokens")), w5: write - w1, w1,
                        out: int(usage.get("output_tokens")), ..Request::default() };
    Some((mid.to_owned(), req))
}

/// The byte offset of a line boundary at or before the first line stamped at or after `since`: the base tail's bisection
/// on the transcript's own stamps (gen3 agentcost.seek).
pub(crate) fn seek(file: &mut std::fs::File, size: u64, since: f64, k: &Knobs) -> std::io::Result<u64> {
    fleetd_infra::tail::seek_since(file, size, since, k.grain, k.probe_lines, stamp_of)
}

#[derive(Default)]
struct Msg {
    req: Request,
    ids: BTreeSet<String>,
    first: u64,
}

/// One transcript read so far: what its bytes from `from` to `offset` said. Keyed on the file's identity (device, inode)
/// and its head bytes, so a file truncated and regrown in place reads as a cold read does.
#[derive(Default)]
struct Cursor {
    key: (u64, u64),
    head: Vec<u8>,
    from: f64,
    offset: u64,
    used: f64,
    touch: u64,
    seen: Option<f64>,
    pending: Vec<(bool, &'static str)>,
    msgs: HashMap<String, Msg>,
    marks: Vec<Mark>,
    /// The fold sources its notices name, each at the notice's time.
    folds: BTreeMap<String, f64>,
}

impl Cursor {
    /// Read what was appended since the last call; start over (one bisection) when the file was replaced, shrank, or the
    /// window now starts before what was read.
    fn refresh(&mut self, path: &Path, from: f64, now: f64, k: &Knobs) {
        self.used = now;
        // A gone, symlinked, or non-regular transcript reads as no records, and its cursor starts over when it is back.
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        // fail-open-allow: gen3 agentcost/codemode skip a transcript that will not open (OSError: continue)
        let Ok(mut file) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
            *self = Cursor { used: now, ..Cursor::default() };
            return;
        };
        let Ok(meta) = file.metadata() else { return };
        if !meta.is_file() {
            *self = Cursor { used: now, ..Cursor::default() };
            return;
        }
        let key = (meta.dev(), meta.ino());
        let mut head = vec![0u8; k.head.min(meta.len() as usize)];
        if file.read_exact(&mut head).is_err() {
            return;
        }
        if key != self.key || !head.starts_with(&self.head) || meta.len() < self.offset || from < self.from {
            let offset = seek(&mut file, meta.len(), from, k).unwrap_or(0);
            *self = Cursor { key, from, offset, used: now, ..Cursor::default() };
        }
        self.head = head;
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let (mut buf, mut chunk) = (Vec::new(), vec![0u8; k.chunk]);
        loop {
            let n = match file.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            let Some(last) = buf.iter().rposition(|&b| b == b'\n') else { continue };
            for raw in buf[..last].split(|&b| b == b'\n') {
                self.line(raw);
                self.offset += raw.len() as u64 + 1;
            }
            buf.drain(..=last);
        }
        if from > self.from {
            self.msgs.retain(|_, m| m.req.at >= from);
            self.marks.retain(|m| m.at >= from);
            self.folds.retain(|_, at| *at >= from);
            self.from = from;
        }
    }

    fn stamped(&mut self, at: Option<f64>) {
        if let Some(at) = at {
            self.marks.extend(self.pending.drain(..).map(|(on, why)| Mark { at, on, why }));
        }
    }

    /// A mode row carries no time: it takes the last stamped row's before it, else the next one's.
    fn mark(&mut self, at: Option<f64>, on: bool, why: &'static str) {
        match at {
            Some(at) => self.marks.push(Mark { at, on, why }),
            None => self.pending.push((on, why)),
        }
    }

    fn line(&mut self, raw: &[u8]) {
        let wanted = [b"\"assistant\"".as_slice(), b"\"repl-mode\"", OFF_NOTE.as_bytes(), FOLD_OF.as_bytes()];
        if !wanted.iter().any(|w| find(raw, w).is_some()) {
            if let Some(at) = stamp_of(raw) {
                self.stamped(Some(at));
                self.seen = Some(at);
            }
            return;
        }
        let Ok(rec) = serde_json::from_slice::<Value>(raw) else { return };
        let own = rec.get("timestamp").and_then(Value::as_str).and_then(epoch);
        self.stamped(own);
        let at = own.or(self.seen);
        self.seen = at;
        if let Some(id) = rec.pointer("/message/content").and_then(Value::as_str).and_then(fold_source) {
            // A notice before the window names only records before it: warm and cold reads both leave it out.
            let at = at.unwrap_or(self.from);
            let first = self.folds.entry(id).or_insert(at);
            *first = first.min(at);
        }
        match rec.get("type").and_then(Value::as_str) {
            Some("repl-mode") => {
                let on = rec.get("replMode") == Some(&Value::Bool(true));
                return self.mark(at, on, if on { "a repl-mode row" } else { "a replMode:false row" });
            }
            Some("system") if content_text(rec.get("content")).contains(OFF_NOTE) => {
                return self.mark(at, false, "the resume notice");
            }
            _ => {}
        }
        let Some((mid, req)) = request_of(&rec) else { return };
        let msg = self.msgs.entry(mid).or_insert_with(|| Msg { first: self.offset, ..Msg::default() });
        if let Some(Value::Array(content)) = rec.pointer("/message/content") {
            let tools = content.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
            for (i, b) in tools.enumerate() {
                let name = b.get("name").and_then(Value::as_str).unwrap_or_default();
                // A kept request sits in the fold AND its source: each call counts once, by its tool_use id.
                let id = b.get("id").and_then(Value::as_str).map_or_else(|| format!("\0{name}\0{i}"), str::to_owned);
                msg.ids.insert(id);
                msg.req.repl |= REPL_TOOLS.contains(&name);
            }
        }
        let stop = rec.pointer("/message/stop_reason").and_then(Value::as_str).map(str::to_owned);
        msg.req = Request { repl: msg.req.repl, stop, ..req };
    }
}

fn content_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// The session id a fold notice names as its source ("This session is a fold of <uuid>").
fn fold_source(text: &str) -> Option<String> {
    let id: String = text[text.find(FOLD_OF)? + FOLD_OF.len()..].chars().take(36).collect();
    let shape = id.len() == 36 && id.char_indices().all(|(i, c)| {
        if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_digit() || ('a'..='f').contains(&c) }
    });
    shape.then_some(id)
}

/// Higher rank wins usage. Every copy precedes its source, even among roots or within a discovery batch.
/// Among ready paths, keep the existing sibling order. Break malformed cycles by the same stable path order.
fn usage_rank(paths: &[PathBuf], cursors: &HashMap<PathBuf, Cursor>, from: f64) -> Vec<usize> {
    let mut sessions = HashMap::<_, Vec<_>>::new();
    for (i, p) in paths.iter().enumerate() {
        if let Some(id) = p.file_stem().and_then(|s| s.to_str()) {
            sessions.entry(id).or_default().push(i);
        }
    }
    let mut incoming = vec![0; paths.len()];
    let sources: Vec<Vec<usize>> = paths.iter().map(|p| {
        cursors.get(p).into_iter().flat_map(|c| &c.folds).filter(|(_, at)| **at >= from)
            .filter_map(|(id, _)| sessions.get(id.as_str())).flatten().copied()
            .inspect(|&i| incoming[i] += 1).collect()
    }).collect();
    let mut pending: BTreeSet<_> = (0..paths.len()).collect();
    let mut ready: BTreeSet<_> = pending.iter().copied().filter(|&i| incoming[i] == 0).collect();
    let mut rank = vec![0; paths.len()];
    while let Some(i) = ready.pop_first().or_else(|| pending.first().copied()) {
        rank[i] = paths.len() - pending.len();
        pending.remove(&i);
        for &j in &sources[i] {
            incoming[j] -= 1;
            if incoming[j] == 0 && pending.contains(&j) {
                ready.insert(j);
            }
        }
    }
    rank
}

struct Merged<'a> {
    req: &'a Request,
    first: (usize, u64),
    rank: usize,
    ids: BTreeSet<&'a str>,
    repl: bool,
}

/// Usage precedence does not move an ID's first encounter (path order, then byte offset), the Gen3 timestamp tie.
/// REPL and call ids join across paths.
fn gather(paths: &[PathBuf], cursors: &HashMap<PathBuf, Cursor>, from: f64, t0: f64, t1: f64) -> (Vec<Request>, Vec<Mark>) {
    let ranks = usage_rank(paths, cursors, from);
    let mut merged: HashMap<&str, Merged<'_>> = HashMap::new();
    let mut marks = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let Some(c) = cursors.get(p) else { continue };
        let rank = ranks[i];
        for (mid, m) in c.msgs.iter().filter(|(_, m)| t0 <= m.req.at && m.req.at < t1) {
            let e = merged.entry(mid).or_insert_with(|| Merged {
                req: &m.req, first: (i, m.first), rank, ids: BTreeSet::new(), repl: false,
            });
            if rank > e.rank {
                (e.req, e.rank) = (&m.req, rank);
            }
            e.ids.extend(m.ids.iter().map(String::as_str));
            e.repl |= m.req.repl;
        }
        marks.extend(c.marks.iter().filter(|m| t0 <= m.at && m.at < t1).cloned());
    }
    let mut reqs: Vec<_> = merged.into_values().collect();
    reqs.sort_unstable_by(|a, b| a.req.at.total_cmp(&b.req.at).then(a.first.cmp(&b.first)));
    let reqs = reqs.into_iter().map(|Merged { req, ids, repl, .. }| {
        let calls = if !ids.is_empty() { Some(ids.len()) } else if req.stop.as_deref() == Some("tool_use") { None } else { Some(0) };
        Request { calls, repl, ..req.clone() }
    }).collect();
    marks.sort_by(|a, b| a.at.total_cmp(&b.at).then(a.on.cmp(&b.on)));
    (reqs, marks)
}

/// The requests grouped in turns: a turn ends at a request whose stop_reason is not tool_use.
pub fn turns(reqs: &[Request]) -> Vec<&[Request]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, r) in reqs.iter().enumerate() {
        if r.stop.as_deref() != Some("tool_use") {
            out.push(&reqs[start..=i]);
            start = i + 1;
        }
    }
    if start < reqs.len() {
        out.push(&reqs[start..]);
    }
    out
}

/// One arm: the turns whose first request is in [t0, t1).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Arm {
    pub turns: usize,
    pub requests: usize,
    pub usd: f64,
    pub hours: f64,
    pub req_turn: Option<f64>,
    pub usd_turn: Option<f64>,
    pub usd_h: f64,
    pub repl: usize,
    pub call_req: Option<f64>,
    pub calls_unread: usize,
    pub ctx_med: Option<f64>,
    pub unpriced: Vec<String>,
}

/// A request's dollars through THE price function, or None when its model has no price (gen3 costplan.request_usd).
pub type Price<'a> = &'a dyn Fn(&Request) -> Option<f64>;

pub fn arm(groups: &[&[Request]], t0: f64, t1: f64, price: Price<'_>) -> Arm {
    let picked: Vec<&&[Request]> = groups.iter().filter(|g| t0 <= g[0].at && g[0].at < t1).collect();
    let reqs: Vec<&Request> = picked.iter().flat_map(|g| g.iter()).collect();
    let (mut usd, mut unpriced) = (0.0, BTreeSet::new());
    for r in &reqs {
        match price(r) {
            Some(d) => usd += d,
            None => {
                unpriced.insert(r.model.clone());
            }
        }
    }
    let hours = (t1 - t0).max(1.0) / HOUR;
    let n = picked.len();
    let per_turn = |x: f64| (n > 0).then(|| x / n as f64);
    let known: Vec<usize> = reqs.iter().filter_map(|r| r.calls).collect();
    let mut ctxs: Vec<u64> = reqs.iter().map(|r| r.prompt()).collect();
    ctxs.sort_unstable();
    let ctx_med = match ctxs.len() {
        0 => None,
        k if k % 2 == 1 => Some(ctxs[k / 2] as f64),
        k => Some((ctxs[k / 2 - 1] + ctxs[k / 2]) as f64 / 2.0),
    };
    Arm { turns: n, requests: reqs.len(), usd, hours, req_turn: per_turn(reqs.len() as f64), usd_turn: per_turn(usd),
          usd_h: usd / hours, repl: reqs.iter().filter(|r| r.repl).count(),
          call_req: (!known.is_empty()).then(|| known.iter().sum::<usize>() as f64 / known.len() as f64),
          calls_unread: reqs.len() - known.len(), ctx_med, unpriced: unpriced.into_iter().collect() }
}

/// The seat's Code Mode state from its own records and the two arms around its first Code Mode request.
pub struct Reading {
    pub state: &'static str,
    pub first: Option<Request>,
    pub split: Option<f64>,
    pub mark: Option<Mark>,
    pub before: Arm,
    pub after: Option<Arm>,
}

pub fn reading(reqs: &[Request], marks: &[Mark], now: f64, hours: f64, price: Price<'_>) -> Reading {
    let first = reqs.iter().find(|r| r.repl).cloned();
    let groups = turns(reqs);
    // The latest word wins: a Code Mode request or an on row against the resume notice or an off row.
    let on_at = reqs.iter().filter(|r| r.repl).map(|r| r.at)
        .chain(marks.iter().filter(|m| m.on).map(|m| m.at)).reduce(f64::max);
    let mark = marks.iter().rfind(|m| !m.on).cloned();
    let state = match (on_at, &mark) {
        (Some(on), Some(off)) if on > off.at => "on",
        (Some(_), None) => "on",
        (_, Some(_)) => "off",
        _ => "none",
    };
    // The split: the first repl-mode row (a fold of a listed seat ends with one), else the first Code Mode request.
    let split = marks.iter().filter(|m| m.on).map(|m| m.at).chain(first.as_ref().map(|r| r.at)).reduce(f64::min);
    let end = split.unwrap_or(now);
    let before = arm(&groups, end - hours * HOUR, end, price);
    let after = split.map(|s| arm(&groups, s, now.min(s + hours * HOUR), price));
    Reading { state, first, split, mark, before, after }
}

fn when(at: f64) -> String {
    let t = UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
    // "YYYY-MM-DDTHH:MM:SSZ" -> "MM-DD HH:MMZ", gen3's strftime("%m-%d %H:%MZ").
    t.get(5..16).map_or(t.clone(), |s| format!("{}Z", s.replacen('T', " ", 1)))
}

fn arm_line(name: &str, a: Option<&Arm>) -> String {
    let Some(a) = a else { return format!("  {name:<6} no Code Mode request yet") };
    if a.turns == 0 {
        return format!("  {name:<6} no turns in {:.1}h", a.hours);
    }
    let calls = a.call_req.map_or_else(|| " n/r".to_owned(), |c| format!("{c:4.2}"));
    format!("  {name:<6} {:4} turns {:5} requests  {:5.2} req/turn  {calls} calls/req  ctx med {:7.0}  ${:.3}/turn  ${:.2}/h over {:.1}h{}{}{}",
            a.turns, a.requests, a.req_turn.unwrap_or_default(), a.ctx_med.unwrap_or_default(), a.usd_turn.unwrap_or_default(),
            a.usd_h, a.hours,
            if a.repl > 0 { format!(", {} in Code Mode", a.repl) } else { String::new() },
            if a.calls_unread > 0 { format!(", calls unread on {} (folded away)", a.calls_unread) } else { String::new() },
            if a.unpriced.is_empty() { String::new() } else { format!("; no price for {}", a.unpriced.join(", ")) })
}

/// The verb's lines for one seat.
pub fn report(seat: &str, sessions: &[String], got: &Reading) -> Vec<String> {
    let short: Vec<&str> = sessions.iter().map(|s| s.get(..8).unwrap_or(s)).collect();
    let mut out = vec![format!("code-mode for {seat}, from session(s) {}",
                               if short.is_empty() { "-".to_owned() } else { short.join(",") })];
    out.push(match (got.state, &got.first, &got.mark) {
        ("on", None, _) => "  ON: the session's mode row says Code Mode, and no Code Mode request has run yet".to_owned(),
        ("on", Some(first), _) => format!("  ON since {}: first Code Mode request {} on {}", when(got.split.unwrap_or(first.at)),
                                         when(first.at), first.model),
        ("off", _, Some(m)) => format!("  OFF: {} at {} pinned the session to the ordinary tools (a resumed session keeps the mode \
it ran in; a NEW session, or a fold carrying {MODE_ROW}, starts in Code Mode)", m.why, when(m.at)),
        _ => "  NONE: no Code Mode request and no mode row in the window".to_owned(),
    });
    out.push(arm_line("before", Some(&got.before)));
    out.push(arm_line("after", got.after.as_ref()));
    let b = &got.before;
    if let (Some(a), Some(br), Some(bu)) = (got.after.as_ref().filter(|a| a.turns > 0 && b.turns > 0), b.req_turn, b.usd_turn) {
        if br != 0.0 && bu != 0.0 {
            out.push(format!("  after/before: {:.2}x requests per turn, {:.2}x dollars per turn",
                             a.req_turn.unwrap_or_default() / br, a.usd_turn.unwrap_or_default() / bu));
        }
    }
    out
}

fn arm_json(a: &Arm) -> Value {
    let med = a.ctx_med.map(|m| if a.requests % 2 == 1 { json!(m as u64) } else { json!(m) });
    json!({"turns": a.turns, "requests": a.requests, "usd": a.usd, "hours": a.hours, "req_turn": a.req_turn,
           "usd_turn": a.usd_turn, "usd_h": a.usd_h, "repl": a.repl, "call_req": a.call_req, "calls_unread": a.calls_unread,
           "ctx_med": med, "unpriced": a.unpriced})
}

/// `fleet q code-mode`'s body: a projection on duty 5's clock, read on demand, its cursors held across calls.
pub struct CodeMode {
    root: PathBuf,
    seats: Seats,
    cursors: Mutex<HashMap<PathBuf, Cursor>>,
    ticks: AtomicU64,
}

fn evict_cursors(cursors: &mut HashMap<PathBuf, Cursor>, keep: &[PathBuf], cap: usize) {
    if cursors.len() <= cap {
        return;
    }
    let mut victims: Vec<(f64, u64, PathBuf)> = cursors.iter()
        .filter(|(p, _)| !keep.contains(p))
        .map(|(p, c)| (c.used, c.touch, p.clone()))
        .collect();
    victims.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, p) in victims.into_iter().take(cursors.len().saturating_sub(cap)) {
        cursors.remove(&p);
    }
}

impl CodeMode {
    /// Over the fleet global dir `root` (its parent is the fleet home the Claude homes expand against).
    pub fn new(root: &Path, seats: Seats) -> CodeMode {
        CodeMode { root: root.to_path_buf(), seats, cursors: Mutex::new(HashMap::new()), ticks: AtomicU64::new(0) }
    }

    /// The main transcripts of the named sessions (ids or prefixes) under each Claude config home's `projects` (gen3
    /// costplan.claude_paths, agentcost.roots): one listing per project folder, none of a transcript's bytes.
    fn claude_paths(&self, s: &Settings, sessions: &BTreeSet<String>) -> Vec<PathBuf> {
        let fleet_home = self.root.parent().unwrap_or(&self.root);
        let mut roots: Vec<PathBuf> = Vec::new();
        for home in fleetd_seats::home::config_homes(&s.words("seatconfig.claude_homes"), fleet_home) {
            if let Ok(real) = std::fs::canonicalize(home.join("projects")) {
                if real.is_dir() && !roots.contains(&real) {
                    roots.push(real);
                }
            }
        }
        let mut out = Vec::new();
        for root in roots {
            let Ok(projects) = std::fs::read_dir(&root) else { continue };
            for project in projects.flatten().filter(|p| p.file_type().is_ok_and(|t| t.is_dir())) {
                let Ok(names) = std::fs::read_dir(project.path()) else { continue };
                let mut found: Vec<PathBuf> = names.flatten().filter(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.ends_with(".jsonl") && sessions.iter().any(|s| name.starts_with(s.as_str()))
                }).map(|e| e.path()).collect();
                found.sort();
                out.extend(found);
            }
        }
        out
    }

    /// The seat's encounter order: roots, then reachable sources by discovery depth, notice time and fold id. Read each
    /// cursor once. This order also breaks usage ties among unrelated paths; `usage_rank` enforces the lineage edges.
    fn read(&self, s: &Settings, k: &Knobs, sessions: &BTreeSet<String>, from: f64, now: f64,
            cursors: &mut HashMap<PathBuf, Cursor>) -> Vec<PathBuf> {
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut order: Vec<((usize, f64, String), PathBuf)> =
            self.claude_paths(s, sessions).into_iter().map(|p| ((0, f64::NEG_INFINITY, name(&p)), p)).collect();
        let (mut pending, mut folds): (Vec<(PathBuf, usize)>, BTreeSet<String>) =
            (order.iter().map(|(_, p)| (p.clone(), 0)).collect(), BTreeSet::new());
        while !pending.is_empty() {
            let mut fresh: BTreeMap<String, (usize, f64)> = BTreeMap::new();
            for (p, depth) in &pending {
                let c = cursors.entry(p.clone()).or_default();
                c.refresh(p, from, now, k);
                c.touch = self.ticks.fetch_add(1, Ordering::Relaxed) + 1;
                for (id, at) in c.folds.iter().filter(|(id, at)| **at >= from && !folds.contains(*id)) {
                    let e = fresh.entry(id.clone()).or_insert((depth + 1, *at));
                    if (depth + 1, *at) < *e {
                        *e = (depth + 1, *at);
                    }
                }
            }
            folds.extend(fresh.keys().cloned());
            pending.clear();
            let ids: BTreeSet<String> = fresh.keys().cloned().collect();
            for p in self.claude_paths(s, &ids) {
                let Some((id, (depth, at))) = fresh.iter().find(|(id, _)| name(&p).starts_with(id.as_str())) else { continue };
                if order.iter().all(|(_, q)| *q != p) {
                    order.push(((*depth, *at, id.clone()), p.clone()));
                    pending.push((p, *depth));
                }
            }
        }
        order.sort_by(|(a, p), (b, q)| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)).then(p.cmp(q)));
        let paths: Vec<PathBuf> = order.into_iter().map(|(_, p)| p).collect();
        evict_cursors(cursors, &paths, MAX_CURSORS);
        paths
    }

    pub fn lines(&self, args: &[String], now: f64) -> Vec<String> {
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(e) => return vec![format!("code-mode: UNKNOWN: {e}")],
        };
        let flag = |name: &str| {
            let i = args.iter().position(|a| a == name)?;
            args.get(i + 1).filter(|v| !v.starts_with('-')).cloned()
        };
        let number = |name: &str, key: &str| flag(name).map_or(Ok(s.number(key).unwrap_or_default()), |v| v.trim().parse::<f64>());
        let (Ok(hours), Ok(lookback)) = (number("--hours", "codemode.hours"), number("--lookback", "codemode.lookback_hours")) else {
            return vec!["code-mode: --hours and --lookback take numbers".to_owned()];
        };
        let known = (self.seats)();
        let listed: BTreeSet<String> = s.words("seatconfig.code_mode_seats").into_iter().filter(|w| !w.trim().is_empty()).collect();
        let names: Vec<String> = match flag("--seat") {
            Some(seat) => vec![seat],
            None => members(&listed, &known, self.root.parent().unwrap_or(&self.root)).into_iter().collect(),
        };
        if names.is_empty() {
            return vec!["code-mode: no seat in seatconfig.code_mode_seats; name one with --seat S [--session ID] [--hours N] \
[--lookback N] [--json]".to_owned()];
        }
        let named: BTreeSet<String> = flag("--session").unwrap_or_default().split(',').filter(|x| !x.is_empty()).map(str::to_owned).collect();
        let k = Knobs::of(&s);
        let setting = tokencost::setting_of(&s);
        let rates = tokencost::ratios(Some(&setting));
        let price = |r: &Request| {
            let tokens = json!({"uncached_input": r.unc, "cached_input": r.read, "cache_write": r.w5 + r.w1,
                                "cache_write_1h": r.w1, "output_non_reasoning": r.out});
            tokencost::price(&tokens, Some(rates), Some(&tokencost::model_price(&r.model, Some(&setting))?), true).usd
        };
        let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
        let (mut out, mut rows) = (Vec::new(), Vec::new());
        for name in names {
            let sessions = if named.is_empty() { known.get(&name).map(|e| e.0.clone()).unwrap_or_default() } else { named.clone() };
            if sessions.is_empty() {
                out.push(format!("code-mode for {name}: no known Claude session; pass --session"));
                continue;
            }
            let t0 = now - lookback * HOUR;
            let from = t0 - k.slack;
            let paths = self.read(&s, &k, &sessions, from, now, &mut cursors);
            let (reqs, marks) = gather(&paths, &cursors, from, t0, now);
            let got = reading(&reqs, &marks, now, hours, &price);
            let sessions: Vec<String> = sessions.into_iter().collect();
            rows.push(json!({"seat": name, "sessions": sessions, "state": got.state, "first": got.first.as_ref().map(|r| r.at),
                             "split": got.split, "before": arm_json(&got.before), "after": got.after.as_ref().map(arm_json)}));
            out.extend(report(&name, &sessions, &got));
        }
        cursors.retain(|_, c| now - c.used <= k.idle);
        evict_cursors(&mut cursors, &[], MAX_CURSORS);
        if args.iter().any(|a| a == "--json") {
            return vec![fleetd_infra::pyjson::dumps_value(&Value::Array(rows), None, true)];
        }
        out
    }
}

/// Every seat code mode covers: the listed names plus each seat whose record names a home a listed seat's record names
/// (gen3 seatconfig.code_mode_members / code_mode_homes); a proxy seat home under `<fleet home>/_global/seats` is no such home.
fn members(listed: &BTreeSet<String>, known: &BTreeMap<String, (BTreeSet<String>, Option<String>)>, fleet_home: &Path)
           -> BTreeSet<String> {
    let real = |h: &Path| std::fs::canonicalize(h).ok();
    let proxy = real(&fleet_home.join("_global").join("seats"));
    let home = |name: &String| known.get(name).and_then(|e| e.1.as_deref()).and_then(|h| real(Path::new(h)));
    let opted: BTreeSet<PathBuf> = listed.iter().filter_map(home)
        .filter(|h| proxy.as_ref().is_none_or(|p| !h.starts_with(p))).collect();
    let mut out = listed.clone();
    out.extend(known.keys().filter(|name| home(name).is_some_and(|h| opted.contains(&h))).cloned());
    out
}

impl Body for CodeMode {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
        Some(self.lines(args, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_are_bounded_by_lru_eviction() {
        let base = std::env::temp_dir().join(format!("codemode-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("fleet").join("_global");
        let projects = base.join("fleet").join("home").join("projects").join("p");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({"seatconfig.claude_homes": ["{fleet_home}/home"], "seatconfig.code_mode_seats": ["s1"]}).to_string(),
        )
        .unwrap();
        let now = 1_800_000_000.0;
        let line = json!({
            "type": "assistant", "timestamp": "2027-01-15T07:50:00Z",
            "message": {"id": "m1", "model": "claude-opus-5-5", "stop_reason": "end_turn",
                        "usage": {"input_tokens": 10, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": 5},
                        "content": []}
        });
        let seats: Seats = Arc::new(BTreeMap::new);
        let cm = CodeMode::new(&global, seats);
        let sid = |i: usize| format!("sess-{i:04}");
        for i in 0..300 {
            let s = sid(i);
            std::fs::write(projects.join(format!("{s}.jsonl")), format!("{line}\n")).unwrap();
            let args: Vec<String> = ["--seat", "s1", "--session", &s].iter().map(|x| (*x).to_owned()).collect();
            let _ = cm.lines(&args, now);
            if i == 100 {
                // Re-touch sess-0000 so true LRU keeps it while sess-0001 is evicted.
                let args0: Vec<String> = ["--seat", "s1", "--session", &sid(0)].iter().map(|x| (*x).to_owned()).collect();
                let _ = cm.lines(&args0, now);
            }
        }
        let cursors = cm.cursors.lock().unwrap();
        assert!(cursors.len() <= 256, "cursors grew unboundedly to {}", cursors.len());
        let p0 = std::fs::canonicalize(projects.join(format!("{}.jsonl", sid(0)))).unwrap();
        let p1 = std::fs::canonicalize(projects.join(format!("{}.jsonl", sid(1)))).unwrap();
        assert!(cursors.contains_key(&p0), "re-touched cursor should survive LRU eviction");
        assert!(!cursors.contains_key(&p1), "oldest untouched cursor should be evicted");
        drop(cursors);
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn cursor_refresh_refuses_symlink_transcript() {
        let dir = std::env::temp_dir().join(format!(
            "g5-w2-codemode-sym-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.jsonl");
        std::fs::File::create(&empty).unwrap();
        let link = dir.join("linked.jsonl");
        symlink(&empty, &link).unwrap();

        let knobs = Knobs::of(&Settings::empty());
        let mut cur = Cursor::default();
        cur.refresh(&empty, 0.0, 1_800_000_000.0, &knobs);
        assert_ne!(cur.key, (0, 0), "a direct regular file supplies a cursor identity");
        cur.refresh(&link, 0.0, 1_800_000_000.0, &knobs);
        assert_eq!(cur.key, (0, 0), "a link must clear the cursor identity");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(cur.marks.is_empty(), "Cursor::refresh must refuse symlinked transcript");
        assert_eq!(cur.offset, 0, "Cursor::refresh must not advance offset on symlink");
    }
}
