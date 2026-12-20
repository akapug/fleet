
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
    ("pulse", true), ("lanes", true), ("stack", false), ("main", false), ("landmeter", false),
    ("mood", false), ("width", true), ("lag", false), ("obligations", false),
];
const SEALED_ROW: &str = "a row from another project";
const TAIL_BYTES: u64 = 2 << 20;
const FRICTION_TAIL: u64 = 512 << 10;
const ITEM_TEXT_CAP: usize = 24 << 10;
const READING_FRESH_S: f64 = 60.0;

struct SeatEntry {
    seat: String,
    project: Option<String>,
    room: Option<String>,
    role: Option<String>,
    state: Option<String>,
    session: Option<String>,
    config_home: Option<String>,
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

fn now_epoch() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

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
        if entry.path().extension().and_then(|x| x.to_str()) == Some("json") { paths.push(entry.path()); }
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
        redact_text(text).split('\n').map(|line| {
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

    fn screen_value(&self, val: Value) -> Value {
        match val {
            Value::String(s) if !s.is_empty() => Value::String(self.screen(&s)),
            Value::Array(arr) => Value::Array(arr.into_iter().map(|v| self.screen_value(v)).collect()),
            Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (if k.is_empty() { k } else { self.screen(&k) }, self.screen_value(v))).collect()),
            other => other,
        }
    }
}

fn redact_text(text: &str) -> String {
    let (mut out, low, bytes, mut i) = (String::with_capacity(text.len()), text.to_ascii_lowercase(), text.as_bytes(), 0);
    while i < bytes.len() {
        let mut hit = false;
        for key in ["password", "passwd", "secret", "api_key", "apikey", "token", "authorization"] {
            if low[i..].starts_with(key) && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
                let mut j = i + key.len();
                while j < bytes.len() && bytes[j] == b' ' { j += 1; }
                if j < bytes.len() && matches!(bytes[j], b'=' | b':') {
                    j += 1;
                    while j < bytes.len() && bytes[j] == b' ' { j += 1; }
                    if key == "authorization" && low[j..].starts_with("bearer ") {
                        j += 7;
                        while j < bytes.len() && bytes[j] == b' ' { j += 1; }
                    }
                    let mut end = j;
                    while end < bytes.len() && !bytes[end].is_ascii_whitespace() && !matches!(bytes[end], b'"' | b'\'' | b',' | b';' | b')' | b']') { end += 1; }
                    if end > j { out.push_str(&text[i..j]); out.push_str("[REDACTED]"); i = end; hit = true; break; }
                }
            }
        }
        if !hit { let ch = text[i..].chars().next().unwrap(); out.push(ch); i += ch.len_utf8(); }
    }
    mask_emails(&out)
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
    let fname = format!("{session}.jsonl");
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for d in dirs.flatten() {
        let cand = d.path().join(&fname);
        let Some(meta) = regular_meta(&cand) else { continue };
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) { best = Some((mtime, cand)); }
    }
    match best { Some((_, p)) => (Some(p), None), None => (None, Some("no readable regular transcript found for session".into())) }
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
    let (since, cap, mut turns, mut fired, mut held) = (now - 86_400.0, limits.max_log_read_bytes as u64, Vec::new(), 0usize, 0usize);
    for path in [&rotated, &primary] {
        match read_opt(path, cap, true) {
            Ok(Some((bytes, cut))) => for line in parse_jsonl_lines(&bytes, cut) {
                let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
                if row.get("t").and_then(Value::as_f64).is_some_and(|t| t < since) { continue; }
                fired += row.get("fired").and_then(Value::as_array).map_or(0, Vec::len);
                held += row.get("withheld").and_then(Value::as_object).map(|m| m.values().filter_map(Value::as_array).map(Vec::len).sum::<usize>()).unwrap_or(0);
                turns.push(row);
            },
            Ok(None) => {}
            Err(why) => return json!({"label": "Store rules fired and held back", "producer": "hooks:firelog", "state": "unknown", "why": why, "value": null}),
        }
    }
    let keep = turns.len().saturating_sub(4);
    json!({"label": "Store rules fired and held back", "producer": "hooks:firelog", "state": "ok", "at": now, "value": {"path": primary.display().to_string(), "turns": turns.into_iter().skip(keep).collect::<Vec<_>>(), "fired": fired, "held": held}})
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
    match at { None => "unknown", Some(t) if now - t > READING_FRESH_S => "stale", Some(_) => "fresh" }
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
) -> Vec<Value> {
    let mut out: Vec<Value> = KERNEL_READINGS.iter().map(|&(name, by_seat)| {
        let verb = if by_seat { format!("fleet q {name} --seat {seat}") } else { format!("fleet q {name}") };
        unk_reading(name, verb, "bones:kernel", "no bones kernel bound to this console")
    }).collect();
    out.push(read_capacity_reading(global, seat, now, limits));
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
                    json!({"name": "score", "verb": "fab score", "producer": "score:refresh", "state": "ok", "freshness": freshness(now, at), "at": at, "text": serde_json::to_string_pretty(&Value::Object(latest)).unwrap_or_default(), "why": null})
                }
            }
            None => unk_reading("score", "fab score".into(), "score:refresh", "score snapshot missing metrics object"),
        },
        Ok(None) => unk_reading("score", "fab score".into(), "score:refresh", "score snapshot not found"),
        Err(why) => unk_reading("score", "fab score".into(), "score:refresh", why),
    });
    let rf_path = global.join(".state/release-follow/last-decision.json");
    out.push(match read_opt(&rf_path, 64 << 10, false) {
        Ok(Some((bytes, _))) => {
            let at = file_mtime(&rf_path);
            json!({"name": "release follower", "verb": "fab release follow status", "producer": "fabd/releasefollow.py decide", "state": "ok", "freshness": freshness(now, at), "at": at, "text": String::from_utf8_lossy(&bytes).into_owned(), "path": rf_path.display().to_string(), "why": null})
        }
        Ok(None) => unk_reading("release follower", "fab release follow status".into(), "fabd/releasefollow.py decide", "last-decision.json not found"),
        Err(why) => unk_reading("release follower", "fab release follow status".into(), "fabd/releasefollow.py decide", why),
    });
    out.push(unk_reading("fab jobs", "fab job list".into(), "fabd job.list", "fabd is not bound to this console"));
    out.push(notary_reading(seat, now, signing_seats));
    out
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

fn default_seat(members: &BTreeMap<String, SeatEntry>, scope: &Scope) -> Option<String> {
    let is_up = |m: &SeatEntry| !matches!(m.state.as_deref(), Some("Crashed" | "Retired" | "Archived" | "Resting"));
    members.values().find(|m| !scope.is_seat_closed(&m.seat) && m.role.as_deref() == Some("lead") && is_up(m))
        .or_else(|| members.values().find(|m| !scope.is_seat_closed(&m.seat)))
        .map(|m| m.seat.clone())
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
    let seat = if !req.is_empty() { req.to_owned() } else { default_seat(&members, &scope).unwrap_or_default() };
    if seat.is_empty() || !members.contains_key(&seat) {
        let why = if seat.is_empty() { "no seats registered".into() } else { format!("no seat named {seat:?} in the register; pick one below") };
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
        match read_opt(tpath, TAIL_BYTES.min(limits.max_log_read_bytes.max(64 << 10) as u64), true) {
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
        json!({"event": ev, "count": got.len(), "bytes": got.iter().map(|i| i.bytes).sum::<usize>(), "last_at": got.last().and_then(|i| i.at), "status": if got.is_empty() { "quiet" } else { "fresh" }, "items": got[keep..].iter().map(|i| item_json(i, &scope)).collect::<Vec<_>>()})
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
    let state_rec = json!({"label": "State line", "producer": "hooks:whisper", "state": "unknown", "why": "no bones kernel bound to this console", "value": null, "parts": []});
    let facts = Map::from_iter([
        ("seat".into(), json!(seat)), ("now".into(), json!(now)), ("seats".into(), json!(roster)),
        ("other_seats".into(), json!(other_seats)), ("open_projects".into(), json!(open_projects)),
        ("project".into(), json!(entry.project)), ("sealed".into(), json!(false)),
        ("stream".into(), json!(format!("/sensors/{}?stream=1", crate::pages_b2::qenc(&seat)))),
        ("binding".into(), json!({"session": entry.session, "transcript": transcript.as_ref().map(|p| p.display().to_string()), "why": bind_why})),
        ("feed".into(), json!({"read_bytes": read_bytes, "read_at": now, "items_held": items.len(), "tail_bytes": TAIL_BYTES, "why": feed_why})),
        ("hooks".into(), Value::Array(hooks)), ("notices".into(), Value::Array(take_kind("notice", 5))),
        ("prompts".into(), Value::Array(take_kind("prompt", 3))), ("chat".into(), Value::Array(chat)),
        ("spawn".into(), spawn.unwrap_or(Value::Null)),
        ("records".into(), json!({"state": state_rec, "rules": rules, "refusals": refusals, "rungs": rungs})),
        ("readings".into(), Value::Array(read_readings(root, global, &seat, now, limits, signing_seats))),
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
