
use crate::backing::{
    read_cached_append_tail_bytes, read_cached_bounded_bytes, read_json_document, PageData,
    ReadError, ReadLimits, SourceReport,
};
use crate::owner_reads::mask_identity;
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const HOOK_ORDER: &[&str] = &[
    "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "PostToolUseFailure",
    "Stop", "StopFailure", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd",
];
const KERNEL_READINGS: &[(&str, bool)] = &[
    ("pulse", true), ("lanes", true), ("stack", false), ("main", false),
    ("mood", false), ("width", true), ("obligations", false),
];
const SEALED_ROW: &str = "a row from another project";
const TAIL_BYTES: u64 = 2 << 20;
const FRICTION_TAIL: u64 = 512 << 10;
const ITEM_TEXT_CAP: usize = 24 << 10;
const READING_FRESH_S: f64 = 60.0;
/// A reading its own timer writes is stale once it is older than this many of that timer's intervals: one pass is missed.
const TIMER_READING_STALE: f64 = 1.5;

struct SeatEntry {
    seat: String,
    project: Option<String>,
    room: Option<String>,
    role: Option<String>,
    state: Option<String>,
    session: Option<String>,
    config_home: Option<String>,
    /// When the record was last written (epoch seconds): the picker's fallback order when no transcript reads.
    updated: Option<f64>,
}

struct Scope {
    open_projects: BTreeSet<String>,
    closed_seats: BTreeSet<String>,
    open_names: BTreeSet<String>,
    closed_names: BTreeSet<String>,
    roots: Vec<String>,
}

struct FedItem {
    kind: &'static str,
    event: String,
    name: String,
    at: Option<f64>,
    bytes: usize,
    text: String,
    via: &'static str,
    cut: bool,
    elided: usize,
}

use fleetd_infra::time::now_epoch;

fn regular_meta(path: &Path) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.file_type().is_file().then_some(meta)
}

fn file_mtime(path: &Path) -> Option<f64> {
    regular_meta(path)?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

fn meta_stamp(path: &Path) -> Option<u64> {
    let meta = regular_meta(path)?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64).unwrap_or(0);
    Some(mtime ^ meta.len().rotate_left(17))
}

type OptBytes = Option<(Arc<[u8]>, bool)>;

fn read_transcript_tail_opt(path: &Path, max_bytes: u64) -> Result<OptBytes, String> {
    if fleetd_infra::transcript::is_packed(path) {
        return match fleetd_infra::transcript::tail(path, max_bytes) {
            Ok((bytes, cut)) => Ok(Some((Arc::from(bytes), cut))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        };
    }
    let got = read_opt(path, max_bytes, true)?;
    if got.as_ref().is_some_and(|(_, cut)| fleetd_infra::transcript::tail_is_packed(path, *cut)) {
        return match fleetd_infra::transcript::tail(path, max_bytes) {
            Ok((bytes, cut)) => Ok(Some((Arc::from(bytes), cut))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        };
    }
    Ok(got)
}

fn read_opt(path: &Path, max_bytes: u64, tail: bool) -> Result<OptBytes, String> {
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if tail {
        return match read_cached_append_tail_bytes(path, cap) {
            Ok((bytes, start)) => Ok(Some((bytes, start > 0))),
            Err(ReadError::NotFound) => Ok(None),
            Err(e) => Err(e.to_string()),
        };
    }
    match read_cached_bounded_bytes(path, cap) {
        Ok(bytes) => Ok(Some((bytes, false))),
        Err(ReadError::NotFound) => Ok(None),
        Err(ReadError::TooLarge) => match read_no_follow(path, max_bytes, false) {
            Ok((bytes, cut)) => Ok(Some((Arc::from(bytes), cut))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e.to_string()),
    }
}

fn read_json_opt(path: &Path, max_bytes: usize) -> Result<Option<(Value, u64)>, String> {
    match read_json_document(path, max_bytes) {
        Ok(doc) => Ok(Some(doc)),
        Err(ReadError::NotFound) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn parse_epoch(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => UtcTimestamp::parse_iso_utc(s).map(|t| { let (sec, ns) = t.unix_parts(); sec as f64 + ns as f64 / 1e9 }),
        _ => None,
    }
}

fn seat_key(seat: &str) -> String {
    let mapped: String = seat.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    let trimmed = mapped.trim_start_matches('.');
    if trimmed.is_empty() { "_unnamed".into() } else { trimmed.to_owned() }
}

fn read_seat_records(root: &Path, limits: &ReadLimits) -> Result<(BTreeMap<String, SeatEntry>, u64), String> {
    let entries = fs::read_dir(root.join("seats")).map_err(|e| {
        if e.kind() == ErrorKind::NotFound { "not found".into() } else { format!("read failed: {e}") }
    })?;
    let mut paths = Vec::new();
    for entry in entries.take(limits.max_directory_records + 1) {
        let entry = entry.map_err(|e| format!("read failed: {e}"))?;
        if entry.file_name().to_str().and_then(fleetd_infra::seat_name::record_of).is_some() { paths.push(entry.path()); }
    }
    if paths.len() > limits.max_directory_records { return Err("source exceeds the configured record bound".into()); }
    paths.sort();
    let (mut map, mut total_bytes) = (BTreeMap::new(), 0u64);
    for path in paths {
        let Some((val, bytes)) = read_json_opt(&path, limits.max_json_document_bytes)? else { continue };
        total_bytes += bytes;
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let seat = str_field(&val, "seat").unwrap_or_else(|| stem.to_owned());
        if seat.is_empty() { continue; }
        map.insert(seat.clone(), SeatEntry {
            seat,
            project: str_field(&val, "project"),
            room: str_field(&val, "room"),
            role: str_field(&val, "role"),
            state: str_field(&val, "state").or_else(|| str_field(&val, "status")),
            session: str_field(&val, "session"),
            config_home: str_field(&val, "config_home"),
            updated: parse_epoch(val.get("updated")),
        });
    }
    Ok((map, total_bytes))
}

fn norm_repo_path(p: &str) -> String {
    fs::canonicalize(p).map(|c| c.display().to_string()).unwrap_or_else(|_| p.trim_end_matches('/').to_owned())
}

fn build_scope(root: &Path, global: &Path, limits: &ReadLimits, members: &BTreeMap<String, SeatEntry>) -> Scope {
    let cap = limits.max_json_document_bytes;
    let home_repo = read_json_opt(&root.join("run/artifact-manifest.json"), cap)
        .ok()
        .flatten()
        .and_then(|(v, _)| str_field(&v, "home_repo"))
        .or_else(|| {
            read_json_opt(&global.join("run/artifact-manifest.json"), cap)
                .ok()
                .flatten()
                .and_then(|(v, _)| str_field(&v, "home_repo"))
        });
    let reg_projects: BTreeMap<String, String> = read_json_opt(&global.join("registry.json"), cap)
        .ok().flatten()
        .and_then(|(v, _)| v.get("projects").and_then(Value::as_object).or_else(|| v.as_object()).cloned())
        .map(|m| m.into_iter().filter_map(|(k, rec)| str_field(&rec, "path").map(|p| (k, p))).collect())
        .unwrap_or_default();

    let mut opened = BTreeSet::new();
    let restricted = if let Some(repo) = home_repo.filter(|_| !reg_projects.is_empty()) {
        let want = norm_repo_path(&repo);
        for (name, path) in &reg_projects { if norm_repo_path(path) == want { opened.insert(name.clone()); } }
        true
    } else {
        for m in members.values() { if let Some(p) = &m.project { opened.insert(p.clone()); } }
        false
    };

    let mut open_rooms: BTreeSet<String>;
    loop {
        open_rooms = members.values().filter(|m| m.project.as_ref().is_some_and(|p| opened.contains(p))).filter_map(|m| m.room.clone()).collect();
        let more: Vec<String> = members.values().filter(|m| m.room.as_ref().is_some_and(|r| open_rooms.contains(r)))
            .filter_map(|m| m.project.clone()).filter(|p| !opened.contains(p)).collect();
        if more.is_empty() { break; }
        opened.extend(more);
    }
    open_rooms.extend(opened.iter().cloned());
    if !restricted {
        let open_names = opened.iter().chain(open_rooms.iter()).chain(members.keys()).map(|s| s.to_ascii_lowercase()).collect();
        return Scope { open_projects: opened, closed_seats: BTreeSet::new(), open_names, closed_names: BTreeSet::new(), roots: Vec::new() };
    }
    let closed_projects: BTreeSet<String> = members.values().filter_map(|m| m.project.clone()).filter(|p| !opened.contains(p)).collect();
    let closed_rooms: BTreeSet<String> = members.values().filter(|m| m.project.as_ref().is_some_and(|p| closed_projects.contains(p)))
        .filter_map(|m| m.room.clone()).chain(closed_projects.iter().cloned()).filter(|r| !open_rooms.contains(r)).collect();
    let closed_seats: BTreeSet<String> = members.values().filter(|m| {
        m.project.as_ref().is_some_and(|p| closed_projects.contains(p))
            || (m.project.is_none() && m.room.as_ref().is_some_and(|r| closed_rooms.contains(r)))
    }).map(|m| m.seat.to_ascii_lowercase()).collect();
    let open_names: BTreeSet<String> = opened.iter().chain(open_rooms.iter()).map(|s| s.to_ascii_lowercase())
        .chain(members.keys().map(|s| s.to_ascii_lowercase()).filter(|s| !closed_seats.contains(s))).collect();
    let closed_names: BTreeSet<String> = closed_projects.iter().chain(closed_rooms.iter()).map(|s| s.to_ascii_lowercase())
        .chain(closed_seats.iter().cloned()).filter(|n| !open_names.contains(n)).collect();
    let mut roots: Vec<String> = closed_names.iter().filter(|r| r.len() >= 5).cloned().collect();
    roots.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    Scope { open_projects: opened, closed_seats, open_names, closed_names, roots }
}

impl Scope {
    fn is_seat_closed(&self, seat: &str) -> bool { self.closed_seats.contains(&seat.to_ascii_lowercase()) }

    fn seals(&self, line: &str) -> bool {
        if self.roots.is_empty() { return false; }
        let low = line.to_ascii_lowercase();
        let bytes = low.as_bytes();
        let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let is_name = |b: u8| is_word(b) || b == b'-';
        for root in &self.roots {
            let mut pos = 0;
            while let Some(rel) = low[pos..].find(root.as_str()) {
                let (start, end) = (pos + rel, pos + rel + root.len());
                if (start == 0 || !is_word(bytes[start - 1])) && (end == bytes.len() || !is_word(bytes[end])) {
                    let (mut a, mut b) = (start, end);
                    while a > 0 && is_name(bytes[a - 1]) { a -= 1; }
                    while b < bytes.len() && is_name(bytes[b]) { b += 1; }
                    if !self.in_own_name(&low[a..b], start - a, end - a, root) { return true; }
                }
                pos = start + low[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
        false
    }

    fn in_own_name(&self, token: &str, start: usize, end: usize, root: &str) -> bool {
        let tb = token.as_bytes();
        for name in &self.open_names {
            if name.len() <= root.len() || !name.contains(root) { continue; }
            let mut pos = 0;
            while let Some(rel) = token[pos..].find(name.as_str()) {
                let (at, stop) = (pos + rel, pos + rel + name.len());
                if at <= start && end <= stop && (at == 0 || tb[at - 1] == b'-') && (stop == tb.len() || tb[stop] == b'-') { return true; }
                pos = at + token[at..].chars().next().map_or(1, char::len_utf8);
            }
        }
        false
    }

    fn row_open(&self, room: &str, sender: &str) -> bool {
        let s = sender.trim().trim_matches(|c| "{}@".contains(c)).to_ascii_lowercase();
        !self.closed_seats.contains(&s) && !self.closed_names.contains(&room.to_ascii_lowercase()) && !self.seals(&format!("{room} {sender}"))
    }

    fn screen(&self, text: &str) -> String {
        self.seal(&mask_emails(&fleetd_infra::mask::mask_text(text)))
    }

    /// A text without its rows and lines of a project outside this page.
    fn seal(&self, text: &str) -> String {
        text.split('\n').map(|line| {
            if let Some((room, sender)) = parse_chat_line(line) {
                if !self.row_open(&room, &sender) || self.seals(line) {
                    return format!("[sealed: {SEALED_ROW}, {} bytes]", line.len());
                }
            } else if self.seals(line) {
                return format!("[sealed: {} bytes naming a project outside this page]", line.len());
            }
            line.to_owned()
        }).collect::<Vec<_>>().join("\n")
    }

    fn screen_value(&self, mut val: Value) -> Value {
        fleetd_infra::mask::mask_value(&mut val);
        self.seal_value(val)
    }

    fn seal_value(&self, val: Value) -> Value {
        match val {
            Value::String(s) if !s.is_empty() => Value::String(self.seal(&mask_emails(&s))),
            Value::Array(arr) => Value::Array(arr.into_iter().map(|v| self.seal_value(v)).collect()),
            Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (if k.is_empty() { k } else { self.screen(&k) }, self.seal_value(v))).collect()),
            other => other,
        }
    }
}

fn mask_emails(text: &str) -> String {
    let (mut out, b, mut i) = (String::with_capacity(text.len()), text.as_bytes(), 0);
    let is_local = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'+' | b'-');
    let is_dom = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-');
    while i < b.len() {
        if b[i] == b'@' && i > 0 && is_local(b[i - 1]) {
            let (mut start, mut end) = (i, i + 1);
            while start > 0 && is_local(b[start - 1]) { start -= 1; }
            while end < b.len() && is_dom(b[end]) { end += 1; }
            while end > i + 1 && b[end - 1] == b'.' { end -= 1; }
            let dom = &text[i + 1..end];
            if dom.rsplit_once('.').is_some_and(|(h, t)| !h.is_empty() && t.len() >= 2 && t.bytes().all(|c| c.is_ascii_alphabetic())) {
                out.truncate(out.len() - (i - start));
                out.push_str(&mask_identity(&text[start..end]));
                i = end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_chat_line(line: &str) -> Option<(String, String)> {
    if !line.starts_with("[fleet chat") { return None; }
    let close = line.find("] ")?;
    let (before_arrow, after_arrow) = line[..close].split_once("\u{2192} ")?;
    if !after_arrow.contains(" @") { return None; }
    let room = before_arrow.split_once('#').and_then(|(_, t)| t.split_whitespace().next()).unwrap_or("");
    let (sender, _) = line[close + 2..].split_once(": ")?;
    if sender.is_empty() || sender.len() > 80 || sender.contains('\n') { return None; }
    Some((room.to_owned(), sender.to_owned()))
}

fn elide_hook_command(text: &str) -> Option<(String, String, usize)> {
    let pos = text.find(" hook error: [")?;
    let (event, tool) = text[..pos].split_once(':').map_or((&text[..pos], None), |(e, t)| (e, Some(t)));
    if event.is_empty() || !event.bytes().all(|b| b.is_ascii_alphabetic()) { return None; }
    if let Some(t) = tool { if t.is_empty() || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') { return None; } }
    let open = pos + " hook error: ".len();
    match text.rfind("]: [fleet ").or_else(|| text.rfind("]: ")) {
        Some(c) if c >= open => Some((event.to_owned(), format!("{}[hook command elided]{}", &text[..open], &text[c + 1..]), c + 1 - open)),
        _ => Some((event.to_owned(), format!("{}[hook command and reason not drawn]", &text[..open]), text.len())),
    }
}

fn find_transcript(entry: &SeatEntry) -> (Option<PathBuf>, Option<String>) {
    let Some(session) = entry.session.as_deref() else { return (None, Some("seat session UNKNOWN".into())) };
    if !session.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) { return (None, Some("seat session id is invalid".into())); }
    let Some(home) = entry.config_home.as_deref().map(Path::new).filter(|p| p.is_absolute()) else {
        return (None, Some("seat config home UNKNOWN".into()));
    };
    let Ok(dirs) = fs::read_dir(home.join("projects")) else { return (None, Some("no transcript found under config home".into())) };
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for d in dirs.flatten() {
        let Some((cand, meta)) = fleetd_infra::transcript::in_folder(&d.path(), session) else { continue };
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) { best = Some((mtime, cand)); }
    }
    match best { Some((_, p)) => (Some(p), None), None => (None, Some("no readable regular transcript found for session".into())) }
}

/// How much of an agent's newest message a seat record carries.
const SAID_CAP: usize = 6 << 10;
/// How much of all the exchange cards together a seat record carries.
const SAID_TURNS_CAP: usize = 24 << 10;
/// How many of the last turns a seat record carries.
const SAID_TURNS_MAX: usize = 8;

/// The words one transcript record carries: the agent's own text, never a helper's (a sidechain).
fn words_of(line: &[u8]) -> Option<(String, Option<f64>)> {
    let rec: Value = serde_json::from_slice(line).ok()?;
    if rec.get("type").and_then(Value::as_str) != Some("assistant") || rec.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let blocks = rec.get("message")?.get("content")?.as_array()?;
    let said: Vec<&str> = blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str)).map(str::trim).filter(|t| t.chars().any(char::is_alphanumeric)).collect();
    (!said.is_empty()).then(|| (said.join("\n\n"), parse_epoch(rec.get("timestamp"))))
}

/// What was written to an agent between its own words, by the one reading the seat's feed uses (`fed_item`): a
/// `<task-notification>`, a `Stop hook feedback` or a record marked meta is a notice to the agent and not a person's
/// words. Only what a person or a peer typed is an `asked` turn; a record the transcript itself marks `prompt` is one.
/// The card the page draws names the speaker from `by`: the record's own `origin.kind`, so a person's words never stand
/// under the agent's name.
fn asked_words(rec: &Value) -> Option<(String, String)> {
    let text = rec.get("message")?.get("content")?.as_str()?.to_owned();
    let kind = rec.get("origin").and_then(|o| str_field(o, "kind"));
    let machine = kind.as_deref() == Some("task-notification") || text.trim_start().starts_with("<task-notification>")
        || text.starts_with("Stop hook feedback") || rec.get("isMeta").and_then(Value::as_bool) == Some(true);
    if machine { return None; }
    match kind.as_deref() {
        // The feed calls these `a person typed` and `a program typed`; anything else the transcript does not name is
        // not shown as somebody's turn, because the record may be a notice under a kind the feed does not know.
        Some("human") | Some("peer") => Some((text, kind?.to_owned())),
        _ => rec.get("origin").is_none().then(|| (text, "prompt".to_owned())),
    }
}

/// The last turns of an agent's own session, newest first, as one record per turn: what it said (`said`) and what was
/// written to it by a person or a peer (`asked`), so a reader sees the exchange and not only its end. A notice, a
/// hook's own words and a tool result are not anybody's turns and go. An `asked` turn carries `by`, the kind the
/// transcript itself names for the record (`human`, `peer` or a bare prompt), so the page labels the speaker by the
/// record's own word and never by the seat's name. The whole holds to [`SAID_TURNS_MAX`] turns and [`SAID_TURNS_CAP`]
/// bytes, each passing the same `Scope::screen` the newest answer always passed.
fn recent_turns(bytes: &[u8], cut: bool, scope: &Scope) -> (Vec<Value>, bool) {
    let mut turns: Vec<Value> = Vec::new();
    let mut whole = 0usize;
    for line in parse_jsonl_lines(bytes, cut) {
        let (kind, text, by, at): (&str, String, Option<String>, Option<f64>) = if let Some((text, at)) = words_of(line) {
            ("said", text, None, at)
        } else {
            let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
            let when = parse_epoch(rec.get("timestamp"));
            match (rec.get("type").and_then(Value::as_str), asked_words(&rec)) {
                (Some("user"), Some((text, by))) => ("asked", text, Some(by), when),
                _ => continue,
            }
        };
        if text.trim().is_empty() { continue; }
        let text = scope.screen(&text);
        let at = at.map(Value::from).unwrap_or(Value::Null);
        let mut row = json!({"kind": kind, "text": text, "at": at});
        if let Some(by) = &by { row["by"] = json!(by); }
        let len = row["text"].as_str().unwrap_or_default().len();
        whole += len;
        if turns.len() < SAID_TURNS_MAX && whole <= SAID_TURNS_CAP { turns.insert(0, row); continue; }
        // The bounds are spent: keep the newest, and say that earlier turns are not here.
        let end = (0..=len).rev().find(|&i| row["text"].as_str().unwrap_or_default().is_char_boundary(i)).unwrap_or(0);
        row["text"] = json!(row["text"].as_str().unwrap_or_default()[..end].to_owned());
        row["cut"] = json!(true);
        turns.insert(0, row);
        break;
    }
    let over = whole > SAID_TURNS_CAP || turns.iter().any(|t| t["cut"] == json!(true));
    (turns, over)
}

/// `said` for one seat: `{text, at, cut, turns}`, or `{why}` when there are no words to show. The same transcript, the
/// same tail bound and the same sealing as the seat's /sensors page: a closed seat reads nothing, and an open seat's
/// words pass `Scope::screen` whole, before they are shortened. `turns` holds the last exchanges newest first, oldest
/// last, and `cut` says whether an earlier one is not here.
fn said_of(entry: &SeatEntry, program: &str, scope: &Scope, limits: &ReadLimits) -> Value {
    if scope.is_seat_closed(&entry.seat) {
        return json!({"why": "sealed: it belongs to a project outside this page's"});
    }
    let path = match find_transcript(entry) {
        (Some(path), _) => path,
        (None, why) => {
            if !program.starts_with("claude") {
                return json!({"why": format!("{program} keeps no transcript this page can read")});
            }
            return json!({"why": match why.as_deref() {
                Some("seat session UNKNOWN") => "its record names no session to read",
                Some("seat config home UNKNOWN") => "its record names no home to read from",
                Some(why) => why,
                None => "no transcript",
            }});
        }
    };
    let tail = TAIL_BYTES.min(limits.max_log_read_bytes.max(64 << 10) as u64);
    match read_opt(&path, tail, true) {
        Ok(Some((bytes, cut))) => {
            let (turns, over) = recent_turns(&bytes, cut, scope);
            // The newest answer is the agent's own newest words: a turn written to it is not an answer.
            let newest = turns.iter().find(|t| t["kind"].as_str() == Some("said")).cloned();
            match &newest {
                None => json!({"why": format!("it wrote no words in the newest {} KB of its transcript", bytes.len().div_ceil(1024))}),
                Some(newest) => {
                    let mut text = newest["text"].as_str().unwrap_or("").to_owned();
                    let whole = text.len();
                    if whole > SAID_CAP {
                        let end = (0..=SAID_CAP).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
                        text.truncate(end);
                    }
                    json!({"text": text, "at": newest["at"].clone(), "cut": whole > SAID_CAP, "turns": turns, "turns_earlier": over})
                }
            }
        }
        Ok(None) => json!({"why": "its transcript vanished before it was read"}),
        Err(why) => json!({"why": format!("its transcript did not read: {why}")}),
    }
}

/// Put `said` on the seat records of the Agents page. Without `only`, on every seat whose state read and that is not
/// archived, gone or retired; with it, on that one seat whatever its state, for its own page.
pub(crate) fn enrich_said(records: &mut [Value], root: &Path, global: &Path, limits: &ReadLimits, only: Option<&str>) {
    let wanted = |rec: &Value| {
        let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
        rec.get("said").is_none() && match only {
            Some(seat) => rec.get("seat").and_then(Value::as_str) == Some(seat),
            None => !matches!(state, "" | "Unknown" | "Archived" | "Gone" | "Retired"),
        }
    };
    if !records.iter().any(wanted) { return; }
    let read = read_seat_records(root, limits).map(|(members, _)| {
        let scope = build_scope(root, global, limits, &members);
        (members, scope)
    });
    for rec in records.iter_mut().filter(|r| wanted(r)) {
        let seat = rec.get("seat").and_then(Value::as_str).unwrap_or_default();
        let said = match &read {
            Ok((members, scope)) => match members.get(seat) {
                Some(entry) => {
                    let program = str_field(rec, "program").or_else(|| str_field(rec, "harness")).unwrap_or_else(|| "its program".into());
                    said_of(entry, &program, scope, limits)
                }
                None => json!({"why": "it has no seat record to find its transcript by"}),
            },
            Err(why) => json!({"why": format!("seat records: {why}")}),
        };
        if let Some(obj) = rec.as_object_mut() { obj.insert("said".into(), said); }
    }
}

fn text_of(val: &Value) -> String {
    match val {
        Value::Array(arr) => arr.iter().map(|c| {
            let v = c.get("text").unwrap_or(c);
            v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())
        }).collect::<Vec<_>>().join("\n"),
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn parse_record(rec: &Value) -> Option<FedItem> {
    if rec.get("isSidechain").and_then(Value::as_bool) == Some(true) { return None; }
    let at = parse_epoch(rec.get("timestamp"));
    let mut item = match rec.get("type").and_then(Value::as_str)? {
        "attachment" => {
            let a = rec.get("attachment")?;
            let atype = a.get("type").and_then(Value::as_str).unwrap_or_default();
            if atype.starts_with("hook_") {
                let event = str_field(a, "hookEvent")?;
                let raw = a.get("content").unwrap_or(&Value::Null);
                let parsed;
                let cv = if atype == "hook_additional_context" {
                    if let Some(s) = raw.as_str().filter(|s| s.starts_with('[')) { parsed = serde_json::from_str::<Value>(s).unwrap_or_else(|_| raw.clone()); &parsed } else { raw }
                } else { raw };
                let text = text_of(cv);
                if text.trim().is_empty() { return None; }
                let via = if atype == "hook_additional_context" { "hook_additional_context" } else { "hook_attachment" };
                FedItem { kind: "hook", name: str_field(a, "hookName").unwrap_or_else(|| event.clone()), event, at, bytes: text.len(), text, via, cut: false, elided: 0 }
            } else if atype == "queued_command" {
                let text = a.get("prompt").and_then(Value::as_str).unwrap_or_default().to_owned();
                let mode = str_field(a, "commandMode").unwrap_or_else(|| "prompt".into());
                FedItem { kind: if mode == "task-notification" { "notice" } else { "prompt" }, event: mode, name: "queued mid-turn".into(), at: parse_epoch(a.get("timestamp")).or(at), bytes: text.len(), text, via: "queued_command", cut: false, elided: 0 }
            } else { return None }
        }
        "system" if rec.get("subtype").and_then(Value::as_str) == Some("stop_hook_summary") => {
            let errs: Vec<String> = rec.get("hookErrors").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).collect()).unwrap_or_default();
            if errs.is_empty() && !rec.get("preventedContinuation").and_then(Value::as_bool).unwrap_or(false) { return None; }
            let text = if !errs.is_empty() { errs.join("\n") } else { str_field(rec, "stopReason").unwrap_or_else(|| "prevented continuation".into()) };
            FedItem { kind: "hook", event: "Stop".into(), name: "Stop (summary)".into(), at, bytes: text.len(), text, via: "stop_hook_summary", cut: false, elided: 0 }
        }
        "user" => {
            let content = rec.get("message").and_then(|m| m.get("content"))?;
            if let Some(arr) = content.as_array() {
                for b in arr {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") && b.get("is_error").and_then(Value::as_bool) == Some(true) {
                        let raw = text_of(b.get("content").unwrap_or(&Value::Null));
                        if let Some((event, shown, elided)) = elide_hook_command(&raw) {
                            return Some(FedItem { kind: "hook", name: format!("{event} refusal"), event, at, bytes: raw.len(), text: shown, via: "tool_result", cut: false, elided });
                        }
                    }
                }
                return None;
            }
            let text = content.as_str()?.to_owned();
            let okind = rec.get("origin").and_then(|o| str_field(o, "kind"));
            if okind.as_deref() == Some("task-notification") || text.trim_start().starts_with("<task-notification>") {
                FedItem { kind: "notice", event: "task-notification".into(), name: "started a turn".into(), at, bytes: text.len(), text, via: "user", cut: false, elided: 0 }
            } else if text.starts_with("Stop hook feedback") {
                FedItem { kind: "hook", event: "Stop".into(), name: "Stop feedback".into(), at, bytes: text.len(), text, via: "user", cut: false, elided: 0 }
            } else {
                let name = match okind.as_deref() { Some("human") => "a person typed".into(), Some("peer") => "a program typed".into(), Some(k) => k.to_owned(), None => "a prompt".into() };
                let event = okind.unwrap_or_else(|| if rec.get("isMeta").and_then(Value::as_bool) == Some(true) { "meta".into() } else { "prompt".into() });
                FedItem { kind: "prompt", event, name, at, bytes: text.len(), text, via: "user", cut: false, elided: 0 }
            }
        }
        _ => return None,
    };
    if item.text.len() > ITEM_TEXT_CAP {
        let mut end = ITEM_TEXT_CAP;
        while !item.text.is_char_boundary(end) { end -= 1; }
        item.text.truncate(end);
        item.cut = true;
    }
    Some(item)
}

fn parse_jsonl_lines(bytes: &[u8], cut: bool) -> impl Iterator<Item = &[u8]> {
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    let mut slice = &bytes[..end];
    if cut { slice = slice.iter().position(|&b| b == b'\n').map_or(&[], |nl| &slice[nl + 1..]); }
    slice.split(|&b| b == b'\n').filter(|l| !l.is_empty())
}

fn item_json(it: &FedItem, scope: &Scope) -> Value {
    json!({"event": it.event, "name": it.name, "at": it.at, "bytes": it.bytes, "via": it.via, "cut": it.cut, "elided": it.elided, "text": scope.screen(&it.text)})
}

fn read_rules(global: &Path, seat: &str, now: f64, limits: &ReadLimits) -> Value {
    let key = seat_key(seat);
    let dir = global.join(".state/whisper-fires");
    let (primary, rotated) = (dir.join(format!("{key}.jsonl")), dir.join(format!("{key}.jsonl.1")));
    let (since, cap, mut turns, mut fired, mut held, mut cut) = (now - 86_400.0, limits.max_log_read_bytes as u64, Vec::new(), 0usize, 0usize, false);
    for path in [&rotated, &primary] {
        match read_opt(path, cap, true) {
            Ok(Some((bytes, was_cut))) => {
                // A tail read holds only the log's end: every total below is a floor, and the page says "at least".
                cut |= was_cut;
                for line in parse_jsonl_lines(&bytes, was_cut) {
                    let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
                    if row.get("t").and_then(Value::as_f64).is_some_and(|t| t < since) { continue; }
                    if let Some(f) = row.get("fired").and_then(Value::as_array) { fired += f.len(); }
                    match row.get("n") {
                        Some(Value::Object(counts)) => held += counts.values().filter_map(Value::as_u64).map(|n| n as usize).sum::<usize>(),
                        Some(Value::Number(n)) => held += n.as_u64().unwrap_or(0) as usize,
                        _ => held += row.get("withheld").and_then(Value::as_object).map(|m| m.values().filter_map(Value::as_array).map(Vec::len).sum::<usize>()).unwrap_or(0),
                    }
                    turns.push(row);
                }
            }
            Ok(None) => {}
            Err(why) => return json!({"label": "Store rules fired and held back", "producer": "hooks:firelog", "state": "unknown", "why": why, "value": null}),
        }
    }
    let keep = turns.len().saturating_sub(4);
    json!({"label": "Store rules fired and held back", "producer": "hooks:firelog", "state": "ok", "at": now, "value": {"path": primary.display().to_string(), "turns": turns.into_iter().skip(keep).collect::<Vec<_>>(), "fired": fired, "held": held, "at_least": cut}})
}

fn read_refusals(global: &Path, seat: &str, session: Option<&str>, now: f64, limits: &ReadLimits) -> (Value, Vec<Value>) {
    let path = global.join(".state/friction.jsonl");
    let (mut rows, mut read_bytes) = (Vec::new(), 0u64);
    match read_opt(&path, FRICTION_TAIL.min(limits.max_log_read_bytes as u64), true) {
        Ok(Some((bytes, cut))) => {
            read_bytes = bytes.len() as u64;
            for line in parse_jsonl_lines(&bytes, cut) {
                let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
                if row.get("seat").and_then(Value::as_str) == Some(seat) || (session.is_some() && row.get("session").and_then(Value::as_str) == session) {
                    rows.push(row);
                }
            }
        }
        Ok(None) => {}
        Err(why) => return (json!({"label": "Refusals", "producer": "hooks:friction", "state": "unknown", "why": why, "value": null}), Vec::new()),
    }
    let keep = rows.len().saturating_sub(6);
    let recent: Vec<Value> = rows.into_iter().skip(keep).collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in &recent { if let Some(reason) = str_field(r, "reason") { *counts.entry(reason).or_default() += 1; } }
    let rungs = counts.into_iter().map(|(name, refused)| json!({"name": name, "refused": refused})).collect();
    (json!({"label": "Refusals", "producer": "hooks:friction", "state": "ok", "at": now, "value": {"path": path.display().to_string(), "rows": recent, "read_bytes": read_bytes}}), rungs)
}

fn freshness(now: f64, at: Option<f64>) -> &'static str {
    freshness_within(now, at, READING_FRESH_S)
}

fn freshness_within(now: f64, at: Option<f64>, fresh_s: f64) -> &'static str {
    match at { None => "unknown", Some(t) if now - t > fresh_s => "stale", Some(_) => "fresh" }
}

/// How old a reading may be that the timer of the fleet setting `every` writes; None when that interval does not read.
/// The release follower's state, in the estate the fleet's settings name.
fn follower_state(global: &Path) -> PathBuf {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let named = Product::fleet(global, None, Catalog::shipped_fleet_arc()).lookup("release.follow.estate_root", None);
    let raw = named.and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_default().replace("{global}", &global.to_string_lossy());
    fleetd_infra::fabhome::absolute(&raw, std::env::var("HOME").ok().as_deref(), None).join(fleetd_infra::release_flips::STATE)
}

fn timer_fresh_s(global: &Path, every: &str) -> Option<f64> {
    use fleetd_store::settings::{catalog::Catalog, products::Product, val};
    let (value, _) = Product::fleet(global, None, Catalog::shipped_fleet_arc()).lookup(every, None)?;
    Some(fleetd_infra::time::span_secs(val::to_serde(&value).as_str()?)? * TIMER_READING_STALE)
}

fn unk_reading(name: &str, verb: String, producer: &str, why: impl Into<String>) -> Value {
    json!({"name": name, "verb": verb, "producer": producer, "state": "unknown", "freshness": "unknown", "at": null, "text": "", "why": why.into()})
}

const CAPACITY_VERB: &str = "fleet capacity board";
const CAPACITY_PRODUCER: &str = "console:capacity";

fn capacity_from_doc(doc: &Value, seat: &str, now: f64, at: Option<f64>) -> Value {
    match seat_capacity_row(doc, seat) {
        Ok(Some(r)) => json!({"name": "capacity", "verb": CAPACITY_VERB, "producer": CAPACITY_PRODUCER, "state": "ok", "freshness": freshness(now, at), "at": at, "text": serde_json::to_string_pretty(&r).unwrap_or_default(), "why": null}),
        Ok(None) => unk_reading("capacity", CAPACITY_VERB.into(), CAPACITY_PRODUCER, "this seat has no row on the capacity board"),
        Err(why) => unk_reading("capacity", CAPACITY_VERB.into(), CAPACITY_PRODUCER, why),
    }
}

fn seat_capacity_row(doc: &Value, seat: &str) -> Result<Option<Value>, &'static str> {
    let Some(arr) = doc.get("rows").or_else(|| doc.get("seats")).and_then(Value::as_array) else {
        return Err("capacity snapshot missing rows or seats array");
    };
    for item in arr {
        if item.get("seat").and_then(Value::as_str) == Some(seat) {
            return Ok(Some(item.clone()));
        }
        if let Some(t) = item.as_array().filter(|t| t.first().and_then(Value::as_str) == Some(seat)) {
            let mut obj = Map::new();
            obj.insert("seat".into(), Value::String(seat.to_owned()));
            for (idx, key) in [(1, "project"), (2, "family"), (3, "running"), (4, "cap"), (5, "detail")] {
                if let Some(v) = t.get(idx) {
                    obj.insert(key.into(), v.clone());
                }
            }
            if let Some(at) = doc.get("at") {
                obj.insert("at".into(), at.clone());
            }
            return Ok(Some(Value::Object(obj)));
        }
    }
    Ok(None)
}

fn read_capacity_reading(global: &Path, seat: &str, now: f64, limits: &ReadLimits) -> Value {
    let cap_path = global.join("capacity.json");
    match read_json_opt(&cap_path, limits.max_json_document_bytes) {
        Ok(Some((doc, _))) => return capacity_from_doc(&doc, seat, now, file_mtime(&cap_path)),
        Err(why) => return unk_reading("capacity", CAPACITY_VERB.into(), CAPACITY_PRODUCER, why),
        Ok(None) => {}
    }
    let lc_path = global.join(".state/lane-capacity.jsonl");
    match read_opt(&lc_path, limits.max_log_read_bytes as u64, true) {
        Ok(Some((bytes, cut))) => {
            let (mut saw_line, mut last) = (false, None);
            for line in parse_jsonl_lines(&bytes, cut) {
                saw_line = true;
                if let Some(v) = serde_json::from_slice::<Value>(line).ok().filter(Value::is_object) {
                    last = Some(v);
                }
            }
            let Some(doc) = last else {
                let why = if saw_line { "shape unreadable: lane-capacity tail has no valid JSON object" } else { "capacity snapshot is empty" };
                return unk_reading("capacity", CAPACITY_VERB.into(), CAPACITY_PRODUCER, why);
            };
            let at = parse_epoch(doc.get("at")).or_else(|| file_mtime(&lc_path));
            capacity_from_doc(&doc, seat, now, at)
        }
        Ok(None) => unk_reading("capacity", CAPACITY_VERB.into(), CAPACITY_PRODUCER, "capacity snapshot not found"),
        Err(why) => unk_reading("capacity", CAPACITY_VERB.into(), CAPACITY_PRODUCER, why),
    }
}

fn read_readings(
    root: &Path,
    global: &Path,
    seat: &str,
    now: f64,
    limits: &ReadLimits,
    signing_seats: Option<&Value>,
) -> (Vec<Value>, Vec<Value>) {
    let kernel_verb = |name: &str| {
        let by_seat = KERNEL_READINGS.iter().find(|(n, _)| *n == name).is_some_and(|(_, b)| *b);
        if by_seat { format!("fleet q {name} --seat {seat}") } else { format!("fleet q {name}") }
    };
    let mut off: Vec<Value> = KERNEL_READINGS.iter().map(|&(name, _)| {
        json!({"name": name, "verb": kernel_verb(name), "why": "no bones kernel bound to this console"})
    }).collect();
    off.push(json!({"name": "fab jobs", "verb": "fab job list", "why": "fabd is not bound to this console"}));
    let mut out = vec![read_capacity_reading(global, seat, now, limits)];
    let cap = limits.max_json_document_bytes;
    let score_path = [
        global.join(".state/score-readings.json"),
        root.join("score-readings.json"),
        global.join("score-readings.json"),
    ]
    .into_iter()
    .find(|p| fs::symlink_metadata(p).is_ok())
    .unwrap_or_else(|| global.join(".state/score-readings.json"));
    out.push(match read_json_opt(&score_path, cap) {
        Ok(Some((doc, _))) => match doc.get("metrics").and_then(Value::as_object) {
            Some(metrics) => {
                let bad: Vec<&str> = metrics.iter().filter(|(_, s)| !s.get("latest").is_some_and(Value::is_object)).map(|(k, _)| k.as_str()).collect();
                if !bad.is_empty() {
                    unk_reading("score", "fab score".into(), "score:refresh", format!("{} has an unreadable metric latest: {}", score_path.display(), bad.join(", ")))
                } else {
                    let latest: Map<String, Value> = metrics.iter().map(|(k, s)| (k.clone(), s.get("latest").cloned().unwrap_or(Value::Null))).collect();
                    let at = file_mtime(&score_path);
                    let fresh_s = timer_fresh_s(global, "scoreboard.every");
                    let fresh = fresh_s.map_or("unknown", |s| freshness_within(now, at, s));
                    json!({"name": "score", "verb": "fab score", "producer": "score:refresh", "state": "ok", "freshness": fresh, "fresh_s": fresh_s, "at": at, "text": serde_json::to_string_pretty(&Value::Object(latest)).unwrap_or_default(), "why": null})
                }
            }
            None => unk_reading("score", "fab score".into(), "score:refresh", "score snapshot missing metrics object"),
        },
        Ok(None) => unk_reading("score", "fab score".into(), "score:refresh", "score snapshot not found"),
        Err(why) => unk_reading("score", "fab score".into(), "score:refresh", why),
    });
    let (rf_path, rf_verb) = (follower_state(global), "fleet jobs list");
    let rf_unk = |why: &str| unk_reading("release follower", rf_verb.into(), "release_follow", why);
    out.push(match read_json_opt(&rf_path, cap) {
        // One tick's whole account runs to many KiB: its opening says what it did.
        Ok(Some((doc, _))) => match doc.get("last").filter(|l| l.is_object()) {
            Some(last) => {
                let at = parse_epoch(last.get("at"));
                let said: String = last.get("said").and_then(Value::as_str).unwrap_or("").chars().take(400).collect();
                let text = json!({"action": last.get("action"), "at": at, "live": last.get("live"), "candidate": last.get("candidate"), "said": said}).to_string();
                json!({"name": "release follower", "verb": rf_verb, "producer": "release_follow", "state": "ok", "freshness": freshness(now, at), "at": at, "text": text, "path": rf_path.display().to_string(), "why": null})
            }
            None => rf_unk("follow-state.json names no last tick"),
        },
        Ok(None) => rf_unk("follow-state.json not found"),
        Err(why) => rf_unk(&why),
    });
    out.push(notary_reading(seat, now, signing_seats));
    (out, off)
}

fn notary_reading(seat: &str, now: f64, signing_seats: Option<&Value>) -> Value {
    let verb = format!("fleet notary status {seat}");
    let Some(doc) = signing_seats else {
        return unk_reading("notary", verb, "notary:status", "notary log not bound to this console");
    };
    if doc.get("state").and_then(Value::as_str) != Some("ok") {
        let why = doc
            .get("why")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("seat notary unread");
        return unk_reading("notary", verb, "notary:status", why);
    }
    let Some(row) = doc
        .get("rows")
        .and_then(Value::as_array)
        .and_then(|rows| rows.iter().find(|r| r.get("seat").and_then(Value::as_str) == Some(seat)))
    else {
        return unk_reading("notary", verb, "notary:status", "no notary log for this seat (notary.enabled off on proxy and no hook notary log)");
    };
    let rc = row.get("rc").and_then(Value::as_i64);
    let line = crate::backing::notary_summary_line(row);
    let at = row
        .get("status")
        .and_then(|s| s.get("witnessed_at"))
        .and_then(Value::as_f64)
        .or(Some(now));
    if rc == Some(0) {
        return json!({
            "name": "notary",
            "verb": verb,
            "producer": "notary:status",
            "state": "ok",
            "freshness": freshness(now, at),
            "at": at,
            "text": line,
            "why": null
        });
    }
    let why = if rc == Some(1) || line.contains("ALTERED") {
        "notary log ALTERED"
    } else {
        "notary check did not succeed"
    };
    json!({
        "name": "notary",
        "verb": verb,
        "producer": "notary:status",
        "state": "unknown",
        "freshness": "unknown",
        "at": at,
        "text": line,
        "why": why
    })
}

const HOOK_FRESH_S: f64 = 3600.0;

fn hook_status(now: f64, last_at: Option<f64>, count: usize) -> &'static str {
    if count == 0 { return "quiet"; }
    match last_at {
        Some(t) if now - t <= HOOK_FRESH_S => "fresh",
        // Older than the fresh window, or undated: neither can prove the seat was fed recently.
        _ => "stale",
    }
}

pub(crate) fn read_page(
    root: &Path,
    global: &Path,
    limits: &ReadLimits,
    arg: &str,
    signing_seats: Option<&Value>,
) -> PageData {
    let (now, seats_dir) = (now_epoch(), root.join("seats"));
    let (members, seats_bytes) = match read_seat_records(root, limits) {
        Ok(got) => got,
        Err(why) => {
            let mut data = PageData::unknown(SourceReport::unknown("seat records", &seats_dir, true, why));
            if !arg.trim().is_empty() { data.facts.insert("seat".into(), Value::String(arg.trim().to_owned())); }
            return data;
        }
    };
    let scope = build_scope(root, global, limits, &members);
    let roster: Vec<String> = members.keys().filter(|s| !scope.is_seat_closed(s)).cloned().collect();
    let (other_seats, open_projects) = (members.len().saturating_sub(roster.len()), scope.open_projects.iter().cloned().collect::<Vec<_>>());
    let req = arg.trim();
    let seat = req.to_owned();
    if seat.is_empty() {
        let mut picker: Vec<Value> = roster.iter().filter_map(|s| members.get(s)).map(|m| {
            let fed = find_transcript(m).0.and_then(|p| file_mtime(&p)).or(m.updated);
            json!({"seat": m.seat, "project": m.project, "role": m.role, "state": m.state, "last_fed": fed})
        }).collect();
        picker.sort_by(|a, b| {
            fn seat_of(v: &Value) -> &str { v.get("seat").and_then(Value::as_str).unwrap_or("") }
            let key = |v: &Value| v.get("last_fed").and_then(Value::as_f64).map_or((0, 0), |t| (1, t.to_bits()));
            key(b).cmp(&key(a)).then_with(|| seat_of(a).cmp(seat_of(b)))
        });
        let facts = Map::from_iter([
            ("seat".into(), json!(seat)), ("now".into(), json!(now)), ("seats".into(), json!(roster)),
            ("other_seats".into(), json!(other_seats)), ("open_projects".into(), json!(open_projects)),
            ("picker".into(), Value::Array(picker)), ("stream".into(), Value::Null),
        ]);
        return PageData::ready(vec![SourceReport::ready("seat records", &seats_dir, true, seats_bytes)], facts);
    }
    if !members.contains_key(&seat) {
        let why = format!("no seat named {seat:?} in the register; pick one below");
        let mut data = PageData::unknown(SourceReport::unknown("seat records", &seats_dir, true, why));
        for (k, v) in [("seat", json!(seat)), ("now", json!(now)), ("seats", json!(roster)), ("other_seats", json!(other_seats)), ("open_projects", json!(open_projects)), ("stream", Value::Null)] {
            data.facts.insert(k.into(), v);
        }
        return data;
    }
    if scope.is_seat_closed(&seat) {
        let facts = Map::from_iter([
            ("seat".into(), json!(seat)), ("now".into(), json!(now)), ("seats".into(), json!(roster)),
            ("other_seats".into(), json!(other_seats)), ("open_projects".into(), json!(open_projects)),
            ("stream".into(), Value::Null), ("sealed".into(), json!(true)),
            ("why".into(), json!("sealed: this seat belongs to a project outside this page's, and this page reads nothing of it")),
        ]);
        return PageData { state: "sealed".into(), sources: vec![SourceReport::ready("seat records", &seats_dir, true, seats_bytes)], facts };
    }

    let entry = &members[&seat];
    let (transcript, bind_why) = find_transcript(entry);
    let (mut items, mut read_bytes, mut feed_why) = (Vec::new(), 0u64, None);
    let mut reports = vec![SourceReport::ready("seat records", &seats_dir, true, seats_bytes)];
    if let Some(ref tpath) = transcript {
        match read_transcript_tail_opt(tpath, TAIL_BYTES.min(limits.max_log_read_bytes.max(64 << 10) as u64)) {
            Ok(Some((bytes, cut))) => {
                read_bytes = bytes.len() as u64;
                reports.push(SourceReport::ready("seat transcript", tpath, true, read_bytes));
                for line in parse_jsonl_lines(&bytes, cut) {
                    if let Ok(rec) = serde_json::from_slice::<Value>(line) { if let Some(it) = parse_record(&rec) { items.push(it); } }
                }
            }
            Ok(None) => feed_why = Some("transcript vanished before read".into()),
            Err(why) => { feed_why = Some(format!("the transcript did not read: {why}")); reports.push(SourceReport::unknown("seat transcript", tpath, true, why)); }
        }
    }

    let mut by_event: BTreeMap<String, Vec<&FedItem>> = BTreeMap::new();
    for it in items.iter().filter(|i| i.kind == "hook") { by_event.entry(it.event.clone()).or_default().push(it); }
    let mut event_order: Vec<String> = HOOK_ORDER.iter().map(|s| (*s).to_owned()).collect();
    for extra in by_event.keys() { if !HOOK_ORDER.contains(&extra.as_str()) { event_order.push(extra.clone()); } }
    let hooks: Vec<Value> = event_order.into_iter().map(|ev| {
        let got = by_event.get(&ev).map(Vec::as_slice).unwrap_or(&[]);
        let keep = got.len().saturating_sub(2);
        json!({"event": ev, "count": got.len(), "bytes": got.iter().map(|i| i.bytes).sum::<usize>(), "last_at": got.last().and_then(|i| i.at), "status": hook_status(now, got.last().and_then(|i| i.at), got.len()), "items": got[keep..].iter().map(|i| item_json(i, &scope)).collect::<Vec<_>>()})
    }).collect();
    let take_kind = |kind: &str, max: usize| -> Vec<Value> {
        let all: Vec<&FedItem> = items.iter().filter(|i| i.kind == kind).collect();
        all[all.len().saturating_sub(max)..].iter().map(|i| item_json(i, &scope)).collect()
    };
    let mut chat = Vec::new();
    for it in items.iter().filter(|i| i.kind == "hook") {
        for line in it.text.split('\n') {
            let Some((room, sender)) = parse_chat_line(line) else { continue };
            if !scope.row_open(&room, &sender) || scope.seals(line) {
                chat.push(json!({"at": it.at, "bytes": line.len(), "sealed": true, "text": SEALED_ROW}));
            } else {
                chat.push(json!({"at": it.at, "wake": format!("{} ({})", it.name, it.event), "room": room, "sender": sender, "bytes": line.len(), "text": scope.screen(line)}));
            }
        }
    }
    if chat.len() > 12 { chat.drain(..chat.len() - 12); }
    let spawn = items.iter().rev().find(|i| i.kind == "hook" && i.name == "PreToolUse:Agent" && i.via == "hook_additional_context").map(|i| item_json(i, &scope));
    let rules = read_rules(global, &seat, now, limits);
    let (refusals, rungs) = read_refusals(global, &seat, entry.session.as_deref(), now, limits);
    let (readings, readings_off) = read_readings(root, global, &seat, now, limits, signing_seats);
    let state_rec = json!({"label": "State line", "producer": "hooks:whisper", "state": "unknown", "why": "no bones kernel bound to this console", "value": null, "parts": []});
    let facts = Map::from_iter([
        ("seat".into(), json!(seat)), ("now".into(), json!(now)), ("seats".into(), json!(roster)),
        ("other_seats".into(), json!(other_seats)), ("open_projects".into(), json!(open_projects)),
        ("project".into(), json!(entry.project)), ("sealed".into(), json!(false)),
        ("stream".into(), json!(format!("/sensors/{}?stream=1", crate::pages_b2::qenc(&seat)))),
        ("binding".into(), json!({"session": entry.session, "transcript": transcript.as_ref().map(|p| p.display().to_string()), "why": bind_why})),
        ("feed".into(), json!({"read_bytes": read_bytes, "read_at": now, "items_held": items.len(), "tail_bytes": TAIL_BYTES, "last_fed": transcript.as_ref().and_then(|p| file_mtime(p)), "why": feed_why})),
        ("hooks".into(), Value::Array(hooks)), ("notices".into(), Value::Array(take_kind("notice", 5))),
        ("prompts".into(), Value::Array(take_kind("prompt", 3))), ("chat".into(), Value::Array(chat)),
        ("spawn".into(), spawn.unwrap_or(Value::Null)),
        ("records".into(), json!({"state": state_rec, "rules": rules, "refusals": refusals, "rungs": rungs})),
        ("readings".into(), Value::Array(readings)), ("readings_off".into(), Value::Array(readings_off)),
    ]);
    let screened = match scope.screen_value(Value::Object(facts)) { Value::Object(m) => m, _ => Map::new() };
    PageData::ready(reports, screened)
}

pub(crate) fn generation(root: &Path, global: &Path, limits: &ReadLimits, seat: &str) -> Option<u64> {
    let clean = seat.trim();
    if !fleetd_seats::record::valid_name(clean) { return None; }
    let mut stamp = meta_stamp(&root.join("seats").join(format!("{clean}.json")))?;
    let (members, _) = read_seat_records(root, limits).ok()?;
    let scope = build_scope(root, global, limits, &members);
    if scope.is_seat_closed(clean) { return None; }
    if let Some((Some(tpath), _)) = members.get(clean).map(find_transcript) {
        if let Some(ts) = meta_stamp(&tpath) { stamp = stamp.wrapping_mul(31).wrapping_add(ts); }
    }
    for path in [
        global.join(".state/whisper-fires").join(format!("{}.jsonl", seat_key(clean))),
        global.join(".state/friction.jsonl"),
    ] {
        if let Some(ps) = meta_stamp(&path) { stamp = stamp.wrapping_mul(31).wrapping_add(ps); }
    }
    Some(stamp)
}

#[cfg(test)]
mod packed_tests {
    use super::*;

    fn stored_frame(bytes: &[u8]) -> Vec<u8> {
        let head = (u32::try_from(bytes.len()).unwrap() << 3 | 1).to_le_bytes();
        [&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38], &head[..3], bytes].concat()
    }

    #[test]
    fn read_page_reads_packed_and_joined_transcripts() {
        let root = std::env::temp_dir().join(format!("fleet-console-sensors-packed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let cfg = root.join("cfg");
        let proj = cfg.join("projects/-w");
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&proj).unwrap();

        let sid = "11111111-2222-4333-8444-555555555555";
        fs::write(
            root.join("seats/alpha.json"),
            json!({"seat": "alpha", "project": "demo", "session": sid, "config_home": cfg.to_string_lossy()}).to_string(),
        ).unwrap();
        let line1 = "{\"type\":\"user\",\"origin\":{\"kind\":\"human\"},\"timestamp\":\"2026-12-22T10:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hold the gate open\"}}\n";
        let packed = proj.join(format!("{sid}.jsonl.zst"));
        fs::write(&packed, stored_frame(line1.as_bytes())).unwrap();

        let limits = ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
        let page = read_page(&root, &global, &limits, "alpha", None);
        assert!(page.facts["binding"]["why"].is_null(), "packed transcript must bind: {:?}", page.facts["binding"]);
        let prompts: Vec<&str> = page.facts["prompts"].as_array().unwrap().iter().filter_map(|p| p["text"].as_str()).collect();
        assert!(prompts.contains(&"hold the gate open"), "packed prompt missing: {prompts:?}");

        // Joined: a short plain file written after packing must keep the packed prompt too.
        let line2 = "{\"type\":\"user\",\"origin\":{\"kind\":\"human\"},\"timestamp\":\"2026-12-22T10:05:00Z\",\"message\":{\"role\":\"user\",\"content\":\"second human prompt\"}}\n";
        fs::write(proj.join(format!("{sid}.jsonl")), line2).unwrap();
        let page2 = read_page(&root, &global, &limits, "alpha", None);
        let prompts2: Vec<&str> = page2.facts["prompts"].as_array().unwrap().iter().filter_map(|p| p["text"].as_str()).collect();
        assert!(
            prompts2.contains(&"hold the gate open") && prompts2.contains(&"second human prompt"),
            "joined prompts missing: {prompts2:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod asked_speaker_tests {
    use super::*;

    /// The turn record carries the kind the transcript itself names, so the page can label the speaker by the record's
    /// own word; the machine rows a notice never reach the turns at all.
    #[test]
    fn a_turn_carries_the_kind_the_transcript_names() {
        let scope = Scope { open_projects: BTreeSet::new(), closed_seats: BTreeSet::new(), open_names: BTreeSet::new(), closed_names: BTreeSet::new(), roots: Vec::new() };
        let rec = |origin: Value, text: &str| json!({"type": "user", "timestamp": "2026-12-24T10:00:00Z", "origin": origin, "message": {"role": "user", "content": text}});
        let bytes = [
            rec(json!({"kind": "human"}), "and the exchange?").to_string(),
            rec(json!({"kind": "peer"}), "a program's line").to_string(),
            json!({"type": "user", "timestamp": "2026-12-24T10:00:01Z", "message": {"role": "user", "content": "a bare prompt"}}).to_string(),
            rec(json!({"kind": "task-notification"}), "<task-notification>x</task-notification>").to_string(),
            rec(json!({"kind": "human"}), "Stop hook feedback: none").to_string(),
            json!({"type": "user", "timestamp": "2026-12-24T10:00:02Z", "toolUseResult": {"stdout": "a tool result"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}}).to_string(),
        ].join("\n") + "\n";
        let (turns, over) = recent_turns(bytes.as_bytes(), false, &scope);
        assert!(!over, "a few short turns are whole");
        let kinds: Vec<&Value> = turns.iter().collect();
        assert_eq!(turns.len(), 3, "only the person's, the peer's and the bare prompt stand: {:?}", turns);
        assert_eq!(kinds[2]["by"], json!("human"), "his question carries its own kind: {:?}", turns);
        assert_eq!(kinds[1]["by"], json!("peer"), "the peer's line carries its kind: {:?}", turns);
        assert_eq!(kinds[0]["by"], json!("prompt"), "the bare prompt reads as a prompt: {:?}", turns);
    }
}
