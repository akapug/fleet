
use crate::backing::{
    read_cached_append_tail_bytes, read_cached_bounded_bytes, read_json_document,
    FileStamp, PageData, ReadError, ReadLimits, SourceReport,
};
use crate::owner_reads::mask_identity;
use fleetd_infra::filecache::AppendProbe;
use fleetd_infra::fs::{open_no_follow, read_no_follow};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
/// The bypass-rung prefix the shared friction fold (`fleetd_infra::friction::category`) reads. Every friction
/// reader uses this default when `friction.bypass_prefix` is unset; the live settings carry no override.
const BYPASS_PREFIX: &str = "bypass:";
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

/// Left as it is on purpose: this returns a u64 *fingerprint* (mtime combined with len) folded across
/// several files into one hash, not a file-stamp copy.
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

fn mask_emails(text: &str) -> String { each_email(text, mask_identity) }

/// The text with what `shown` gives in the place of every mail address in it: a whole one, one a cut title ends in, and
/// the half of one, a name and its "@" with nothing after ("your kit@ account").
pub(crate) fn each_email(text: &str, shown: impl Fn(&str) -> String) -> String {
    let (mut out, b, mut i) = (String::with_capacity(text.len()), text.as_bytes(), 0);
    let is_local = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'+' | b'-');
    let is_dom = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-');
    while i < b.len() {
        if b[i] == b'@' && i > 0 && is_local(b[i - 1]) {
            let (mut start, mut end) = (i, i + 1);
            while start > 0 && is_local(b[start - 1]) { start -= 1; }
            while end < b.len() && is_dom(b[end]) { end += 1; }
            while end > i + 1 && b[end - 1] == b'.' { end -= 1; }
            let (dom, rest) = (&text[i + 1..end], &text[end..]);
            let whole = dom.rsplit_once('.').is_some_and(|(h, t)| !h.is_empty() && t.len() >= 2 && t.bytes().all(|c| c.is_ascii_alphabetic()));
            // "@{" and "@(" are code.
            let half = if dom.is_empty() { rest.chars().next().is_none_or(|c| c.is_whitespace() || ".,;:!?)]}>\"'`|\u{2026}\u{2019}\u{201d}".contains(c)) }
                else { dom.starts_with(|c: char| c.is_ascii_alphabetic()) && (rest.starts_with('\u{2026}') || rest.starts_with("...")) };
            if whole || half && b[i - 1].is_ascii_alphanumeric() && b[start..i].iter().any(u8::is_ascii_alphabetic) {
                out.truncate(out.len() - (i - start));
                out.push_str(&shown(&text[start..end]));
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

/// Where an agent's transcript was last found: for which session, and when it was looked for.
struct Place { session: String, path: Option<PathBuf>, looked: Instant }
/// By the agent's home and its name, so a new session takes the place of the one before it.
static PLACES: Mutex<BTreeMap<(String, String), Place>> = Mutex::new(BTreeMap::new());
/// How long "it is nowhere" stands before a page looks again.
const NOWHERE_STANDS: Duration = Duration::from_secs(30);
const NOWHERE: &str = "no readable regular transcript found for session";

/// [`find_transcript`] for a page that shows many agents: the place it was found at last, while it stands there. A
/// look is two stats in every folder of the home's `projects`, and one home held 924 of them for 36 agents. The
/// Agents page's read looks anew for all of them, behind the draw, so a session that went on in another folder is
/// found there.
fn known_transcript(entry: &SeatEntry) -> (Option<PathBuf>, Option<String>) {
    if let (Some(home), Some(session)) = (&entry.config_home, &entry.session) {
        let places = PLACES.lock().unwrap_or_else(|p| p.into_inner());
        match places.get(&(home.clone(), entry.seat.clone())).filter(|p| p.session == *session) {
            Some(Place { path: Some(path), .. }) if regular_meta(path).is_some() => return (Some(path.clone()), None),
            Some(Place { path: None, looked, .. }) if looked.elapsed() < NOWHERE_STANDS => return (None, Some(NOWHERE.into())),
            _ => {}
        }
    }
    find_transcript(entry)
}

#[cfg(test)]
thread_local! { static LOOKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn find_transcript(entry: &SeatEntry) -> (Option<PathBuf>, Option<String>) {
    #[cfg(test)]
    LOOKS.with(|n| n.set(n.get() + 1));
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
    let path = best.map(|(_, p)| p);
    let place = Place { session: session.to_owned(), path: path.clone(), looked: Instant::now() };
    PLACES.lock().unwrap_or_else(|p| p.into_inner()).insert((home.display().to_string(), entry.seat.clone()), place);
    let why = path.is_none().then(|| NOWHERE.to_owned());
    (path, why)
}

/// How much of an agent's newest message a seat record carries.
const SAID_CAP: usize = 6 << 10;

/// The words one transcript record carries: the agent's own text, never a helper's (a sidechain).
fn words_of(line: &[u8]) -> Option<(String, Option<f64>)> { words_in(&serde_json::from_slice(line).ok()?) }

fn words_in(rec: &Value) -> Option<(String, Option<f64>)> {
    if rec.get("type").and_then(Value::as_str) != Some("assistant") || rec.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let blocks = rec.get("message")?.get("content")?.as_array()?;
    let said: Vec<&str> = blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str)).map(str::trim).filter(|t| t.chars().any(char::is_alphanumeric)).collect();
    (!said.is_empty()).then(|| (said.join("\n\n"), parse_epoch(rec.get("timestamp"))))
}

/// What was typed to an agent, or handed to it as if typed: a prompt of its own, or one that waited in its queue while it
/// worked. `kind` is the word the transcript itself has for who typed it.
struct Typed { text: String, kind: Option<String>, mode: Option<String>, meta: bool, pictures: usize, at: Option<f64> }

/// The one reading of what was typed, for the seat's feed and for the exchanges of its lane. A tool's answer is none.
fn typed(rec: &Value) -> Option<Typed> {
    let at = parse_epoch(rec.get("timestamp"));
    let (from, content, mode, at) = match rec.get("type").and_then(Value::as_str)? {
        "user" => (rec, rec.get("message")?.get("content")?, None, at),
        "attachment" => {
            let a = rec.get("attachment").filter(|a| a["type"] == "queued_command")?;
            (a, a.get("prompt")?, Some(str_field(a, "commandMode").unwrap_or_else(|| "prompt".into())), parse_epoch(a.get("timestamp")).or(at))
        }
        _ => return None,
    };
    let kind = from.get("origin").and_then(|o| str_field(o, "kind"));
    let meta = [rec, from].iter().any(|r| r.get("isMeta").and_then(Value::as_bool) == Some(true));
    let (text, pictures) = match content {
        Value::String(s) => (s.clone(), 0),
        // Words that came with a picture are a list of blocks, as a tool's answer is; only a kind it names tells them apart
        // from what the program itself put there.
        Value::Array(blocks) if (kind.is_some() || !meta) && !blocks.iter().any(|b| b["type"] == "tool_result") => (
            blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
            blocks.iter().filter(|b| b["type"] == "image").count(),
        ),
        _ => return None,
    };
    (pictures > 0 || !text.trim().is_empty()).then_some(Typed { text, kind, mode, meta, pictures, at })
}

impl Typed {
    /// A task that came back, whichever way it was handed over: a notice to the agent, nobody's words.
    fn is_notice(&self) -> bool {
        [&self.kind, &self.mode].iter().any(|k| k.as_deref() == Some("task-notification")) || self.text.trim_start().starts_with("<task-notification>")
    }

    /// Who the transcript says typed it: `human`, `peer`, or a bare `prompt` that names nobody. None for what the program
    /// itself put there, and for a kind the feed does not know: it may be a notice.
    fn by(&self) -> Option<&'static str> {
        if self.is_notice() || self.text.starts_with("Stop hook feedback") { return None; }
        match self.kind.as_deref() {
            Some("human") if !self.meta => Some("human"),
            Some("peer") => Some("peer"),
            None if !self.meta => Some("prompt"),
            _ => None,
        }
    }
}

/// What a turn carries of its words: the newest exchanges whole, up to this, and an earlier one up to [`SAID_CAP`].
const WHOLE_CAP: usize = 64 << 10;
/// Exchanges that carry their words whole: the newest, and the one before it while the newest has no answer yet.
const WHOLE_EXCHANGES: usize = 2;
/// How much of a remark made while working is carried, and how much of all of them; past it, and in an exchange that does
/// not carry its words whole, they are only counted.
const REMARK_CAP: usize = 600;
const REMARKS_CAP: usize = 3 << 10;
/// How many exchanges an open lane reads back.
const EXCHANGES_MAX: usize = 5;

/// Whether a transcript line can hold somebody's words. Most of a transcript is tools and what they answered, and only a
/// line that passes here is parsed.
fn may_hold_words(line: &[u8]) -> bool {
    let Ok(line) = std::str::from_utf8(line) else { return false };
    let has = |word: &str| line.contains(word);
    // Asked first: a tool's answer names itself near its start, and those lines are nearly all there is to read.
    !has("\"tool_result\"") && (has("\"user\"") || has("\"assistant\"") && has("\"text\"") || has("\"queued_command\""))
}

/// The exchanges at the end of an agent's own session, newest first, one record a turn: what it said (`said`; `going` when it
/// went on working after it) and what was typed to it (`asked`, with `by`, [`Typed::by`], and `pictures`). Read from the end
/// until [`EXCHANGES_MAX`] exchanges are whole, so the bounds drop the oldest; the flag says there are earlier ones, or may be.
/// The last words before the next question are the answer; the ones before those are remarks, short, and past their bound
/// one record says how many more there are. Every text passes `Scope::screen` before it is shortened. The second flag says
/// that [`EXCHANGES_MAX`] are here.
fn recent_turns(bytes: &[u8], cut: bool, scope: &Scope) -> (Vec<Value>, bool, bool) {
    let (mut turns, mut remarks, mut dropped): (Vec<Value>, usize, usize) = (Vec::new(), 0, 0);
    // The exchange being read, whether its answer is in, and whether what stands above it ends it.
    let (mut exchange, mut answered, mut opened) = (0, false, false);
    let clip = |text: &str, cap: usize| -> (String, bool) {
        let mut text = scope.screen(text);
        let over = text.len() > cap;
        if over { text.truncate((0..=cap).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0)); }
        (text, over)
    };
    for line in parse_jsonl_lines(bytes, cut).rev().filter(|l| may_hold_words(l)) {
        let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
        let mut row;
        if let Some((text, at)) = words_in(&rec) {
            if opened {
                (exchange, answered, opened) = (exchange + 1, false, false);
                if exchange >= EXCHANGES_MAX { return (turns, true, true); }
            }
            let cap = if !std::mem::replace(&mut answered, true) { if exchange < WHOLE_EXCHANGES { WHOLE_CAP } else { SAID_CAP } }
                else if exchange < WHOLE_EXCHANGES && remarks < REMARKS_CAP { REMARK_CAP } else { dropped += 1; continue };
            let (text, over) = clip(&text, cap);
            if cap == REMARK_CAP { remarks += text.len(); }
            row = json!({"kind": "said", "text": text, "at": at});
            if over { row["cut"] = json!(true); }
            if rec["message"]["stop_reason"] == "tool_use" { row["going"] = json!(true); }
        } else {
            let Some(t) = typed(&rec).filter(|_| rec.get("isSidechain").and_then(Value::as_bool) != Some(true)) else { continue };
            let Some(by) = t.by() else { continue };
            let (text, over) = clip(&t.text, if by == "peer" { REMARK_CAP } else { SAID_CAP });
            row = json!({"kind": "asked", "text": text, "at": t.at, "by": by});
            // Words that waited in the queue can stand there and again as the prompt they became.
            if turns.last().is_some_and(|l| l["kind"] == "asked" && l["by"] == by && l["text"] == row["text"]) { continue; }
            if over { row["cut"] = json!(true); }
            if t.pictures > 0 { row["pictures"] = json!(t.pictures); }
            opened |= opens(&row);
        }
        if dropped > 0 { turns.push(json!({"kind": "more", "n": std::mem::take(&mut dropped)})); }
        turns.push(row);
    }
    if dropped > 0 { turns.push(json!({"kind": "more", "n": dropped})); }
    (turns, cut, opened && exchange + 1 >= EXCHANGES_MAX)
}

/// Whether a turn opens an exchange: a person's words, and a bare prompt that is no program's own mark. What a program typed
/// belongs to the exchange it came in.
pub(crate) fn opens(turn: &Value) -> bool {
    turn["kind"] == "asked" && match turn["by"].as_str() {
        Some("human") => true,
        Some("prompt") => !turn["text"].as_str().unwrap_or("").trim_start().starts_with(['<', '[']),
        _ => false,
    }
}

/// Whether a complete line starting at `line_start` in a file of length `file_len` falls inside a `cap`-byte tail read
/// (matching `read_no_follow(path, cap, true)` + `parse_jsonl_lines(_, cut)`).
fn line_visible_in_tail(line_start: u64, file_len: u64, cap: u64) -> bool {
    file_len <= cap || line_start > file_len - cap
}

/// An agent's newest words and the file byte offset where that line starts.
fn newest_said_at(bytes: &[u8], base_offset: u64, cut: bool, scope: &Scope) -> Option<(u64, Value)> {
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    let start = if cut {
        bytes[..end].iter().position(|&b| b == b'\n').map_or(end, |nl| nl + 1)
    } else {
        0
    };
    let mut cursor = end;
    while cursor > start {
        let line_end = cursor - 1;
        let line_start = bytes[start..line_end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(start, |p| start + p + 1);
        let line = &bytes[line_start..line_end];
        cursor = line_start;
        if line.is_empty() || !may_hold_words(line) { continue; }
        let Some((text, at)) = words_of(line) else { continue };
        let mut text = scope.screen(&text);
        let over = text.len() > SAID_CAP;
        if over { text.truncate((0..=SAID_CAP).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0)); }
        return Some((base_offset + line_start as u64, json!({"text": text, "at": at, "cut": over})));
    }
    None
}

/// [`find_transcript`], or [`known_transcript`].
type Find = fn(&SeatEntry) -> (Option<PathBuf>, Option<String>);

const NO_TRANSCRIPT: &str = "keeps no transcript this page can read";

/// Rooms and rows of each that one agent's page reads for its last posts.
const POST_ROOMS: usize = 4;
const POST_ROWS: usize = 400;
const POSTS_SHOWN: usize = 5;

/// What an agent with no transcript to read last posted in its rooms (never a private lane), newest first, screened and
/// sealed as its own words are. Each room is read from its end alone.
fn own_posts(root: &Path, global: &Path, entry: &SeatEntry, scope: &Scope) -> Vec<Value> {
    let store = fleetd_chat::store::ChatStore::new(root.join("chat"), global);
    let (roster, _) = fleetd_chat::roster::roster_checked_shared(&store);
    let joined = roster.get(&entry.seat).and_then(|row| row.get("rooms")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let mut rooms: Vec<&str> = Vec::new();
    for room in entry.room.as_deref().into_iter().chain(joined) {
        if !room.starts_with("dm-") && !rooms.contains(&room) { rooms.push(room); }
    }
    let mut posts: Vec<(f64, Value)> = Vec::new();
    for room in rooms.into_iter().take(POST_ROOMS).filter(|room| scope.row_open(room, &entry.seat)) {
        for row in crate::voice_lookups::recent_rows(&store, room, POST_ROWS) {
            if row.get("from").and_then(Value::as_str) != Some(entry.seat.as_str()) { continue; }
            let Some(said) = row.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) else { continue };
            let at = row.get("ts").and_then(Value::as_str).and_then(fleetd_infra::time::parse_ts_epoch);
            let mut text = scope.screen(&crate::chat::unmarked(said).0);
            let over = text.len() > SAID_CAP;
            if over { text.truncate((0..=SAID_CAP).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0)); }
            posts.push((at.unwrap_or(0.0), json!({"room": room, "text": text, "at": at, "cut": over})));
        }
    }
    posts.sort_by(|a, b| b.0.total_cmp(&a.0));
    posts.into_iter().take(POSTS_SHOWN).map(|(_, post)| post).collect()
}

/// One agent's own transcript, or why there is none to show. A closed seat's is not looked for.
fn own_transcript(entry: &SeatEntry, program: &str, scope: &Scope, find: Find) -> Result<PathBuf, String> {
    if scope.is_seat_closed(&entry.seat) { return Err("sealed: it belongs to a project outside this page's".into()); }
    match find(entry) {
        (Some(path), _) => Ok(path),
        (None, _) if !program.starts_with("claude") => Err(format!("{program} {NO_TRANSCRIPT}")),
        (None, why) => Err(match why.as_deref() {
            Some("seat session UNKNOWN") => "its record names no session to read",
            Some("seat config home UNKNOWN") => "its record names no home to read from",
            Some(why) => why,
            None => "no transcript",
        }.to_owned()),
    }
}

/// The end of a transcript, and whether an earlier part is not here.
fn tail_of(path: &Path, tail: u64) -> Result<(Arc<[u8]>, bool), String> {
    match read_opt(path, tail, true) {
        Ok(Some(read)) => Ok(read),
        Ok(None) => Err("its transcript vanished before it was read".into()),
        Err(why) => Err(format!("its transcript did not read: {why}")),
    }
}

/// How much of a transcript's end every page reads.
fn page_tail(limits: &ReadLimits) -> u64 { TAIL_BYTES.min(limits.max_log_read_bytes.max(64 << 10) as u64) }

/// Initial small tail window before expanding toward `page_tail`: 64 KiB holds the newest 8 turns on most active
/// seats and keeps 40+ seats' tails well under `FILE_CACHE_MAX_BYTES` instead of thrashing on every `/seats` draw.
const SAID_TAIL_INITIAL: u64 = 64 << 10;
/// How much wider each next look is, so that a quiet seat's whole page tail is reached in a few reads.
const SAID_TAIL_GROWTH: u64 = 4;
const SAID_CACHE_MAX_ENTRIES: usize = 256;
const STATUS_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Clone)]
struct SaidIncremental {
    probe: AppendProbe,
    said_line_start: Option<u64>,
}

#[derive(Clone)]
struct SaidEntry {
    tick: u64,
    stamp: FileStamp,
    val: Value,
    inc: Option<SaidIncremental>,
}

#[derive(Default)]
struct SaidCache {
    tick: u64,
    entries: HashMap<(PathBuf, u64, u64), SaidEntry>,
}

static SAID_CACHE: OnceLock<Mutex<SaidCache>> = OnceLock::new();

fn said_cache() -> &'static Mutex<SaidCache> {
    SAID_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.sensors.said_cache",
                "sensors.rs:SAID_CACHE",
                "stat+AppendProbe newest-said summary cache for /seats",
            )
            .bound(SAID_CACHE_MAX_ENTRIES);
            let Some(held) = SAID_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c
                    .entries
                    .iter()
                    .map(|((p, _, _), e)| {
                        let txt = e.val.get("text").or_else(|| e.val.get("why")).and_then(Value::as_str).map_or(0, str::len);
                        (p.as_os_str().len() + txt + 320) as u64
                    })
                    .sum();
                r.entries(c.entries.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(SaidCache::default())
    })
}

type OffsetValue = (u64, Value);

#[derive(Clone)]
struct StatusIncremental {
    probe: AppendProbe,
    status_hit: Option<OffsetValue>,
    text_hit: Option<OffsetValue>,
}

#[derive(Clone)]
struct StatusEntry {
    tick: u64,
    stamp: FileStamp,
    val: Value,
    inc: Option<StatusIncremental>,
}

#[derive(Default)]
struct StatusCache {
    tick: u64,
    entries: HashMap<(PathBuf, u64, String, u64), StatusEntry>,
}

static STATUS_CACHE: OnceLock<Mutex<StatusCache>> = OnceLock::new();

fn status_cache() -> &'static Mutex<StatusCache> {
    STATUS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.sensors.status_cache",
                "sensors.rs:STATUS_CACHE",
                "stat+AppendProbe newest-status summary cache for /home and voice",
            )
            .bound(STATUS_CACHE_MAX_ENTRIES);
            let Some(held) = STATUS_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c
                    .entries
                    .iter()
                    .map(|((p, _, face, _), e)| {
                        let txt = e.val.get("status").or_else(|| e.val.get("text")).or_else(|| e.val.get("why"))
                            .and_then(Value::as_str).map_or(0, str::len);
                        (p.as_os_str().len() + face.len() + txt + 384) as u64
                    })
                    .sum();
                r.entries(c.entries.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(StatusCache::default())
    })
}

fn open_regular_no_follow(path: &Path) -> Option<(fs::File, FileStamp)> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    // fail-open-allow: incremental cache helper returns None to fall back to cold read_no_follow which surfaces errors.
    let file = open_no_follow(path, &mut opts, true).ok()?;
    let meta = file.metadata().ok()?;
    meta.file_type().is_file().then(|| (file, FileStamp::from_meta(&meta)))
}

fn read_delta_bytes(file: &mut fs::File, start: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    // fail-open-allow: incremental delta read failure falls back to the cold read_no_follow path which surfaces errors.
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity(len);
    file.take(len as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn scope_fingerprint(scope: &Scope) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for s in &scope.closed_seats {
        mix(s.as_bytes());
    }
    mix(b"|");
    for s in &scope.open_names {
        mix(s.as_bytes());
    }
    mix(b"|");
    for s in &scope.roots {
        mix(s.as_bytes());
    }
    h
}

/// `said` for one seat: `{text, at, cut}`, its newest words, or `{why}` when there are none to show.
fn said_of(entry: &SeatEntry, program: &str, scope: &Scope, limits: &ReadLimits, find: Find) -> Value {
    let path = match own_transcript(entry, program, scope, find) {
        Ok(path) => path,
        Err(why) => return json!({"why": why}),
    };
    let cap = page_tail(limits);
    let sfp = scope_fingerprint(scope);
    let key = (path.clone(), cap, sfp);
    let stamp = FileStamp::of_file(&path);
    let mut cached_inc: Option<(Value, SaidIncremental)> = None;
    if let Some(st) = stamp {
        if let Ok(mut c) = said_cache().lock() {
            if let Some(e) = c.entries.get(&key) {
                if e.stamp == st {
                    c.tick = c.tick.wrapping_add(1);
                    let tick = c.tick;
                    if let Some(slot) = c.entries.get_mut(&key) {
                        slot.tick = tick;
                        return slot.val.clone();
                    }
                } else if plain(&path) {
                    if let Some(inc) = e.inc.as_ref() {
                        cached_inc = Some((e.val.clone(), inc.clone()));
                    }
                }
            }
        }
    }

    // Incremental O(delta) fast path for growing plain `.jsonl` transcripts: verify prefix with AppendProbe
    // and scan only the newly appended bytes past `probe.read_to` instead of re-reading 64 KiB..2 MiB.
    if let Some((prev_val, inc)) = cached_inc {
        if let Some((mut file, post_stamp)) = open_regular_no_follow(&path) {
            if inc.probe.prefix_matches(&mut file, post_stamp) {
                let delta = post_stamp.len.saturating_sub(inc.probe.read_to);
                if delta <= cap {
                    if let Some(buf) = read_delta_bytes(&mut file, inc.probe.read_to, delta as usize) {
                        let new_complete_end = buf
                            .iter()
                            .rposition(|&b| b == b'\n')
                            .map_or(inc.probe.read_to, |p| inc.probe.read_to + p as u64 + 1);
                        let (new_line_start, out) = match newest_said_at(&buf, inc.probe.read_to, false, scope) {
                            Some((off, val)) if line_visible_in_tail(off, post_stamp.len, cap) => (Some(off), val),
                            Some(_) => (None, no_words(post_stamp.len.min(cap) as usize)),
                            None => match inc.said_line_start {
                                Some(off) if line_visible_in_tail(off, post_stamp.len, cap) => (Some(off), prev_val),
                                _ => (None, no_words(post_stamp.len.min(cap) as usize)),
                            },
                        };
                        if FileStamp::of_file(&path) == Some(post_stamp) {
                            let new_inc = (new_complete_end > 0)
                                .then(|| AppendProbe::capture(&mut file, post_stamp, new_complete_end).ok())
                                .flatten()
                                .map(|probe| SaidIncremental { probe, said_line_start: new_line_start });
                            if let Ok(mut c) = said_cache().lock() {
                                c.tick = c.tick.wrapping_add(1);
                                let tick = c.tick;
                                c.entries.insert(key, SaidEntry { tick, stamp: post_stamp, val: out.clone(), inc: new_inc });
                            }
                        }
                        return out;
                    }
                }
            }
        }
    }

    let mut step = SAID_TAIL_INITIAL.min(cap);
    let mut found_line_start: Option<u64> = None;
    let mut last_read: Option<(usize, Option<usize>)> = None;
    let out = loop {
        let (bytes, cut) = match read_no_follow(&path, step, true) {
            Ok(read) => read,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                break json!({"why": "its transcript vanished before it was read"});
            }
            Err(why) => break json!({"why": format!("its transcript did not read: {why}")}),
        };
        let base_off = stamp.map_or(0, |st| st.len.saturating_sub(bytes.len() as u64));
        last_read = Some((bytes.len(), bytes.iter().rposition(|&b| b == b'\n')));
        if let Some((off, said)) = newest_said_at(&bytes, base_off, cut, scope) {
            found_line_start = Some(off);
            break said;
        }
        if !cut || step >= cap {
            break no_words(bytes.len());
        }
        step = (step.saturating_mul(SAID_TAIL_GROWTH)).min(cap);
    };

    if let Some(st) = stamp {
        if FileStamp::of_file(&path) == Some(st) {
            let inc = if plain(&path) {
                last_read.and_then(|(read_len, last_nl)| {
                    let nl = last_nl?;
                    let base_off = st.len.saturating_sub(read_len as u64);
                    let complete_end = base_off + nl as u64 + 1;
                    let (mut file, fstamp) = open_regular_no_follow(&path)?;
                    if fstamp != st { return None; }
                    let probe = AppendProbe::capture(&mut file, st, complete_end).ok()?;
                    Some(SaidIncremental { probe, said_line_start: found_line_start })
                })
            } else {
                None
            };
            if let Ok(mut c) = said_cache().lock() {
                if !c.entries.contains_key(&key) {
                    while c.entries.len() >= SAID_CACHE_MAX_ENTRIES {
                        let Some(oldest) = c.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                            break;
                        };
                        c.entries.remove(&oldest);
                    }
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.entries.insert(key, SaidEntry { tick, stamp: st, val: out.clone(), inc });
            }
        }
    }
    out
}

fn no_words(read: usize) -> Value { json!({"why": format!("it wrote no words in the newest {} KB of its transcript", read.div_ceil(1024))}) }

/// `said` for the agent whose lane is open: [`said_of`] with `turns`, the newest first ([`recent_turns`]), `turns_earlier`,
/// whether an earlier one is not here, and `read_to`, where a [`Follow`] goes on.
pub(crate) fn lane_said(seat: &str, root: &Path, global: &Path, limits: &ReadLimits) -> Value {
    let members = match read_seat_records(root, limits) { Ok((members, _)) => members, Err(why) => return json!({"why": format!("seat records: {why}")}) };
    let scope = build_scope(root, global, limits, &members);
    let Some(entry) = members.get(seat) else { return json!({"why": "it has no seat record to find its transcript by"}) };
    let path = match own_transcript(entry, "its program", &scope, find_transcript) { Ok(path) => path, Err(why) => return json!({"why": why}) };
    // Taken before the read: what is written in between is told twice, never missed.
    let read_to = Some(&path).filter(|p| plain(p)).and_then(|p| regular_meta(p)).map(|m| m.len());
    let mut step = page_tail(limits);
    loop {
        let (bytes, cut) = match tail_of(&path, step) {
            Ok(read) => read,
            Err(why) => return json!({"why": why}),
        };
        let (turns, over, full) = recent_turns(&bytes, cut, &scope);
        if full || !cut || step >= TAIL_BYTES {
            // The newest answer is the agent's own newest words: a turn written to it is not an answer.
            let Some(newest) = turns.iter().find(|t| t["kind"] == "said") else { return no_words(bytes.len()) };
            return json!({"text": newest["text"], "at": newest["at"], "cut": newest["cut"] == json!(true), "turns": turns, "turns_earlier": over, "read_to": read_to});
        }
        // One lane alone reads this far back, and only while what every page reads holds too few exchanges.
        step = TAIL_BYTES;
    }
}

/// A transcript its session still writes; a packed one no longer grows.
fn plain(path: &Path) -> bool { path.extension().is_some_and(|e| e == "jsonl") }

/// How much of new transcript one look reads; past it there are words for certain.
const FOLLOW_MAX: u64 = 1 << 20;

/// An open lane's place in its agent's own transcript.
pub(crate) struct Follow { path: PathBuf, at: u64 }

/// Follow the transcript of the agent that owns `lane`, from `at`. None for a sealed agent, and for one without a transcript
/// that grows. The seat records are read here and never again: a new session is found when the page asks anew.
pub(crate) fn follow(lane: &str, at: u64, root: &Path, global: &Path, limits: &ReadLimits) -> Option<Follow> {
    let (members, _) = read_seat_records(root, limits).ok()?;
    let entry = members.values().find(|e| fleetd_chat::store::dm_room(&e.seat) == lane)?;
    if build_scope(root, global, limits, &members).is_seat_closed(&entry.seat) { return None; }
    find_transcript(entry).0.filter(|p| plain(p)).map(|path| Follow { path, at })
}

impl Follow {
    /// Whether somebody's words were written since the last look. One stat when nothing was, else only what is new is read:
    /// a tool that answers is no reason to draw the page again.
    pub(crate) fn spoke(&mut self) -> bool {
        let Some(len) = regular_meta(&self.path).map(|m| m.len()) else { return false };
        if len == self.at { return false; }
        if len < self.at || len - self.at > FOLLOW_MAX { self.at = len; return true; }
        let mut new = Vec::new();
        // fail-open-allow: a look that did not read says nothing new and keeps its place, so the next one reads it again
        let read = fs::File::open(&self.path).and_then(|mut f| {
            use std::io::{Read, Seek};
            f.seek(std::io::SeekFrom::Start(self.at))?;
            f.take(len - self.at).read_to_end(&mut new)
        });
        let Some(end) = read.ok().and_then(|_| new.iter().rposition(|&b| b == b'\n')) else { return false };
        self.at += end as u64 + 1;
        // A line whose start was read before does not parse here: it counts as words.
        let spoke = parse_jsonl_lines(&new, false).filter(|l| may_hold_words(l)).any(|l| serde_json::from_slice::<Value>(l).map_or(true, |rec| {
            words_in(&rec).is_some() || rec.get("isSidechain").and_then(Value::as_bool) != Some(true) && typed(&rec).is_some_and(|t| t.by().is_some())
        }));
        spoke
    }
}

/// What the newest status line in `text` says has changed, when it holds one.
fn status_in<'a>(text: &'a str, face: &str) -> Option<&'a str> { text.lines().rev().find_map(|l| fleetd_infra::statusline::changed(l, face)) }

/// What a page reads where it shows one line of an agent's words: [`status_in`], else the words as they are.
pub(crate) fn one_line<'a>(text: &'a str, face: &str) -> &'a str { status_in(text, face).unwrap_or(text) }

/// The newest status line (`{status, at}`) and newest assistant words (`{text, at}`) with their file byte offsets.
fn newest_status_at(
    bytes: &[u8],
    base_offset: u64,
    cut: bool,
    face: &str,
    scope: &Scope,
) -> (Option<OffsetValue>, Option<OffsetValue>) {
    let holds = |line: &[u8], word: &str| std::str::from_utf8(line).is_ok_and(|l| l.contains(word));
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    let start = if cut {
        bytes[..end].iter().position(|&b| b == b'\n').map_or(end, |nl| nl + 1)
    } else {
        0
    };
    let mut newest_text: Option<(u64, Value)> = None;
    let mut cursor = end;
    while cursor > start {
        let line_end = cursor - 1;
        let line_start = bytes[start..line_end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(start, |p| start + p + 1);
        let line = &bytes[line_start..line_end];
        cursor = line_start;
        if line.is_empty() { continue; }
        // With its newest words in hand, only a line that can hold a status line is worth reading.
        if !holds(line, if newest_text.is_some() { "ACL" } else { "\"assistant\"" }) { continue; }
        let Some((text, at)) = words_of(line) else { continue };
        let text = scope.screen(&text);
        let off = base_offset + line_start as u64;
        if let Some(status) = status_in(&text, face) {
            return (Some((off, json!({"status": status, "at": at}))), newest_text);
        }
        newest_text.get_or_insert_with(|| (off, json!({"text": text, "at": at})));
    }
    (None, newest_text)
}

fn status_of(path: &Path, near_cap: u64, face: &str, scope: &Scope, sfp: u64) -> Value {
    let key = (path.to_path_buf(), near_cap, face.to_owned(), sfp);
    let stamp = FileStamp::of_file(path);
    let mut cached_inc: Option<StatusIncremental> = None;
    if let Some(st) = stamp {
        if let Ok(mut c) = status_cache().lock() {
            if let Some(e) = c.entries.get(&key) {
                if e.stamp == st {
                    c.tick = c.tick.wrapping_add(1);
                    let tick = c.tick;
                    if let Some(slot) = c.entries.get_mut(&key) {
                        slot.tick = tick;
                        return slot.val.clone();
                    }
                } else if plain(path) {
                    cached_inc = e.inc.clone();
                }
            }
        }
    }

    if let Some(inc) = cached_inc {
        if let Some((mut file, post_stamp)) = open_regular_no_follow(path) {
            if inc.probe.prefix_matches(&mut file, post_stamp) {
                let delta = post_stamp.len.saturating_sub(inc.probe.read_to);
                if delta <= TAIL_BYTES {
                    if let Some(buf) = read_delta_bytes(&mut file, inc.probe.read_to, delta as usize) {
                        let new_complete_end = buf
                            .iter()
                            .rposition(|&b| b == b'\n')
                            .map_or(inc.probe.read_to, |p| inc.probe.read_to + p as u64 + 1);
                        let (delta_st, delta_txt) = newest_status_at(&buf, inc.probe.read_to, false, face, scope);
                        let status_hit = delta_st
                            .or(inc.status_hit)
                            .filter(|(off, _)| line_visible_in_tail(*off, post_stamp.len, TAIL_BYTES));
                        let text_hit = delta_txt
                            .or(inc.text_hit)
                            .filter(|(off, _)| line_visible_in_tail(*off, post_stamp.len, TAIL_BYTES));
                        let out = if let Some((_, v)) = &status_hit {
                            v.clone()
                        } else if let Some((_, v)) = &text_hit {
                            v.clone()
                        } else {
                            let why = if post_stamp.len > TAIL_BYTES { "it wrote no words lately" } else { "it wrote no words yet" };
                            json!({"why": why})
                        };
                        if FileStamp::of_file(path) == Some(post_stamp) {
                            let new_inc = (new_complete_end > 0)
                                .then(|| AppendProbe::capture(&mut file, post_stamp, new_complete_end).ok())
                                .flatten()
                                .map(|probe| StatusIncremental { probe, status_hit, text_hit });
                            if let Ok(mut c) = status_cache().lock() {
                                c.tick = c.tick.wrapping_add(1);
                                let tick = c.tick;
                                c.entries.insert(key, StatusEntry { tick, stamp: post_stamp, val: out.clone(), inc: new_inc });
                            }
                        }
                        return out;
                    }
                }
            }
        }
    }

    // Progressive tail via read_no_follow (avoiding FILE_CACHE churn): 64 KiB -> near_cap -> TAIL_BYTES.
    let mut fallback: Option<(u64, Value)> = None;
    let mut status_hit: Option<(u64, Value)> = None;
    let mut last_cut = false;
    let mut last_read: Option<(usize, Option<usize>)> = None;
    let mut prev_step = 0u64;
    let out = 'scan: {
        for step in [SAID_TAIL_INITIAL.min(near_cap), near_cap, TAIL_BYTES] {
            if step <= prev_step { continue; }
            prev_step = step;
            let (bytes, cut) = match read_no_follow(path, step, true) {
                Ok(read) => read,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    break 'scan json!({"why": "its transcript vanished before it was read"});
                }
                Err(why) => break 'scan json!({"why": format!("its transcript did not read: {why}")}),
            };
            last_cut = cut;
            let base_off = stamp.map_or(0, |st| st.len.saturating_sub(bytes.len() as u64));
            last_read = Some((bytes.len(), bytes.iter().rposition(|&b| b == b'\n')));
            let (st_hit, txt_hit) = newest_status_at(&bytes, base_off, cut, face, scope);
            if fallback.is_none() {
                fallback = txt_hit;
            }
            if let Some((off, v)) = st_hit {
                status_hit = Some((off, v.clone()));
                break 'scan v;
            }
            if !cut {
                break 'scan fallback.as_ref().map(|(_, v)| v.clone()).unwrap_or_else(|| json!({"why": "it wrote no words yet"}));
            }
        }
        fallback.as_ref().map(|(_, v)| v.clone()).unwrap_or_else(|| {
            json!({"why": if last_cut { "it wrote no words lately" } else { "it wrote no words yet" }})
        })
    };

    if let Some(st) = stamp {
        if FileStamp::of_file(path) == Some(st) {
            let inc = if plain(path) {
                last_read.and_then(|(read_len, last_nl)| {
                    let nl = last_nl?;
                    let base_off = st.len.saturating_sub(read_len as u64);
                    let complete_end = base_off + nl as u64 + 1;
                    let (mut file, fstamp) = open_regular_no_follow(path)?;
                    if fstamp != st { return None; }
                    let probe = AppendProbe::capture(&mut file, st, complete_end).ok()?;
                    Some(StatusIncremental { probe, status_hit, text_hit: fallback })
                })
            } else {
                None
            };
            if let Ok(mut c) = status_cache().lock() {
                if !c.entries.contains_key(&key) {
                    while c.entries.len() >= STATUS_CACHE_MAX_ENTRIES {
                        let Some(oldest) = c.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                            break;
                        };
                        c.entries.remove(&oldest);
                    }
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.entries.insert(key, StatusEntry { tick, stamp: st, val: out.clone(), inc });
            }
        }
    }
    out
}

/// What each of `seats` (its name, its program and its face) last said has changed, by [`newest_status_at`]; or `{why}`.
pub(crate) fn statuses(seats: &[(&str, &str, &str)], root: &Path, global: &Path, limits: &ReadLimits) -> Vec<Value> {
    let read = read_seat_records(root, limits).map(|(members, _)| {
        let scope = build_scope(root, global, limits, &members);
        let sfp = scope_fingerprint(&scope);
        (scope, sfp, members)
    });
    let near_cap = page_tail(limits);
    seats.iter().map(|(seat, program, face)| {
        let path = read.as_ref().map_err(|why| format!("seat records: {why}")).and_then(|(scope, sfp, members)| {
            let entry = members.get(*seat).ok_or("it has no seat record to find its transcript by")?;
            let path = own_transcript(entry, program, scope, known_transcript)?;
            Ok((path, scope, *sfp))
        });
        match path {
            Ok((path, scope, sfp)) => status_of(&path, near_cap, face, scope, sfp),
            Err(why) => json!({"why": why}),
        }
    }).collect()
}

/// An agent that has a record here.
pub(crate) struct Agent { pub seat: String, pub project: Option<String>, pub session: Option<String> }

/// Every agent that has a record here; None when the records do not read.
pub(crate) fn agents(root: &Path, limits: &ReadLimits) -> Option<Vec<Agent>> {
    Some(read_seat_records(root, limits).ok()?.0.into_values().map(|e| Agent { seat: e.seat, project: e.project, session: e.session }).collect())
}

/// Put `said` on the seat records of the Agents page. Without `only`, on every seat whose state read and that is not
/// archived, gone or retired; with it, on that one seat whatever its state, for its own page.
/// `known` reads each transcript where it was found last ([`known_transcript`]), for a draw that cannot wait for a look.
pub(crate) fn enrich_said(records: &mut [Value], root: &Path, global: &Path, limits: &ReadLimits, only: Option<&str>, known: bool) {
    let wanted = |rec: &Value| {
        let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
        // Its own page reads on where the list left no words to read: its room posts go there (own_posts).
        let unread = rec.get("said").is_none_or(|said| only.is_some() && said["why"].as_str().is_some_and(|why| why.ends_with(NO_TRANSCRIPT)));
        unread && match only {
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
                    let mut said = said_of(entry, &program, scope, limits, if known { known_transcript } else { find_transcript });
                    // The agent's own page alone reads rooms: the table draws every seat.
                    if only.is_some() && said["why"].as_str().is_some_and(|why| why.ends_with(NO_TRANSCRIPT)) {
                        let posts = own_posts(root, global, entry, scope);
                        if !posts.is_empty() { said["posts"] = Value::Array(posts); }
                    }
                    said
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
                let t = typed(rec)?;
                FedItem { kind: if t.is_notice() { "notice" } else { "prompt" }, event: t.mode.unwrap_or_default(), name: "queued mid-turn".into(), at: t.at, bytes: t.text.len(), text: t.text, via: "queued_command", cut: false, elided: 0 }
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
            }
            let t = typed(rec)?;
            let (notice, text, okind) = (t.is_notice(), t.text, t.kind);
            if notice {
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

fn parse_jsonl_lines(bytes: &[u8], cut: bool) -> impl DoubleEndedIterator<Item = &[u8]> {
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
    // The one shared fold (`fleetd_infra::friction::category`) tells a refusal, a bypass and a rewrite apart. Count
    // each by its own name and show only the refusals under "Refusals": a rewrite — the grep that ran the cheaper way,
    // nobody stopped — is never folded into the refusal count.
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    match read_opt(&path, FRICTION_TAIL.min(limits.max_log_read_bytes as u64), true) {
        Ok(Some((bytes, cut))) => {
            read_bytes = bytes.len() as u64;
            for line in parse_jsonl_lines(&bytes, cut) {
                let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
                if row.get("seat").and_then(Value::as_str) == Some(seat) || (session.is_some() && row.get("session").and_then(Value::as_str) == session) {
                    let cat = fleetd_infra::friction::category(&row, BYPASS_PREFIX).unwrap_or("unclassified");
                    *counts.entry(cat).or_default() += 1;
                    if cat == "refusal" {
                        rows.push(row);
                    }
                }
            }
        }
        Ok(None) => {}
        Err(why) => return (json!({"label": "Refusals", "producer": "hooks:friction", "state": "unknown", "why": why, "value": null}), Vec::new()),
    }
    let keep = rows.len().saturating_sub(6);
    let recent: Vec<Value> = rows.into_iter().skip(keep).collect();
    let mut rung_counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in &recent { if let Some(reason) = str_field(r, "reason") { *rung_counts.entry(reason).or_default() += 1; } }
    let rungs = rung_counts.into_iter().map(|(name, refused)| json!({"name": name, "refused": refused})).collect();
    (json!({"label": "Refusals", "producer": "hooks:friction", "state": "ok", "at": now, "value": {"path": path.display().to_string(), "rows": recent, "counts": counts, "read_bytes": read_bytes}}), rungs)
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

    /// The fault: the seat page's "Refusals" channel folded every friction row into one count, so a rewrite — the grep
    /// that ran the cheaper way, nobody stopped — was labelled a refusal. The shared fold
    /// (`fleetd_infra::friction::category`) tells them apart; this fixture holds one refusal, one bypass and one
    /// rewrite and requires three separate counts of one, never folded into one (a test that passes when all three are
    /// folded proves nothing).
    #[test]
    fn read_refusals_keeps_a_refusal_a_bypass_and_a_rewrite_separate() {
        let root = std::env::temp_dir().join(format!("fleet-console-sensors-refusal-fold-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        fs::create_dir_all(global.join(".state")).unwrap();
        let lines = [
            // A real refusal: a guard stopped the seat (no kind, a reason that is not a bypass).
            json!({"ts": "2026-12-24T00:00:01Z", "guard": "argv-guard", "seat": "lead-seat", "session": "s", "reason": "PreToolUse:Bash:hub-cost", "why": "a real refusal"}),
            // A declared bypass: the seat skipped a rung on purpose.
            json!({"ts": "2026-12-24T00:00:02Z", "guard": "argv-guard", "seat": "lead-seat", "session": "s", "reason": "bypass:FAB_DOCREF_SKIP"}),
            // A rewrite: the grep ran the cheaper way, nobody was stopped.
            json!({"ts": "2026-12-24T00:00:03Z", "guard": "argv-guard", "seat": "lead-seat", "session": "s", "reason": "bypass:rewrite.hub-cost", "kind": "rewrite"}),
        ];
        let doc = lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n";
        fs::write(global.join(".state/friction.jsonl"), doc).unwrap();
        let limits = ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
        let (refusals, _rungs) = read_refusals(&global, "lead-seat", None, 0.0, &limits);
        let counts = &refusals["value"]["counts"];
        assert_eq!(counts["refusal"], 1, "the real refusal is one refusal, not folded with the rest: {refusals}");
        assert_eq!(counts["bypass"], 1, "a bypass is a bypass, never a refusal: {refusals}");
        assert_eq!(counts["rewrite"], 1, "a rewrite is a rewrite, never a refusal: {refusals}");
        let rows = refusals["value"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "only the real refusal is shown as a refusal row: {rows:?}");
        assert_eq!(rows[0]["why"], "a real refusal");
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
        let (turns, over, _) = recent_turns(bytes.as_bytes(), false, &scope);
        assert!(!over, "a few short turns are whole");
        let kinds: Vec<&Value> = turns.iter().collect();
        assert_eq!(turns.len(), 3, "only the person's, the peer's and the bare prompt stand: {:?}", turns);
        assert_eq!(kinds[2]["by"], json!("human"), "his question carries its own kind: {:?}", turns);
        assert_eq!(kinds[1]["by"], json!("peer"), "the peer's line carries its kind: {:?}", turns);
        assert_eq!(kinds[0]["by"], json!("prompt"), "the bare prompt reads as a prompt: {:?}", turns);
        let many: String = (0..20).map(|n| json!({"type": "assistant", "message": {"content": [{"type": "text", "text": format!("answer {n}")}]}}).to_string() + "\n").collect();
        let (turns, over, _) = recent_turns(many.as_bytes(), false, &scope);
        assert!(!over && turns.len() == 20 && turns[0]["text"] == "answer 19", "{turns:?}");
    }

    /// danger: reached-people: 401 of 1,003 of his messages of a week were typed while the agent worked, and none of them stood in its
    /// lane, nor one that came with a picture.
    #[test]
    fn words_typed_while_it_works_and_words_with_a_picture_are_not_lost() {
        let scope = Scope { open_projects: BTreeSet::new(), closed_seats: BTreeSet::new(), open_names: BTreeSet::new(), closed_names: BTreeSet::new(), roots: Vec::new() };
        let queued = |kind: &str, mode: &str, prompt: Value| json!({"type": "attachment", "timestamp": "2026-12-24T10:00:01Z", "attachment": {"type": "queued_command", "prompt": prompt, "commandMode": mode, "origin": {"kind": kind}}}).to_string();
        let picture = json!([{"type": "text", "text": "look at this"}, {"type": "image", "source": {"data": "AAAA"}}]);
        let bytes = [
            json!({"type": "user", "timestamp": "2026-12-24T10:00:00Z", "origin": {"kind": "human"}, "message": {"role": "user", "content": picture}}).to_string(),
            json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "text", "text": "Looking."}]}}).to_string(),
            queued("human", "prompt", json!("and the other one")),
            queued("task-notification", "task-notification", json!("a helper is done")),
            queued("peer", "prompt", json!("a program's line")),
        ].join("\n") + "\n";
        let (turns, _, _) = recent_turns(bytes.as_bytes(), false, &scope);
        let seen: Vec<_> = turns.iter().map(|t| (t["text"].as_str().unwrap(), t["by"].as_str(), t["pictures"].as_u64(), t["going"] == true)).collect();
        assert_eq!(seen, [("a program's line", Some("peer"), None, false), ("and the other one", Some("human"), None, false), ("Looking.", None, None, true), ("look at this", Some("human"), Some(1), false)]);
    }

    /// danger: stuck: enrich_said reads 2 MiB per seat upfront, thrashing the 64 MiB console FILE_CACHE across 40+ seats on every /seats build
    #[test]
    fn enrich_said_uses_progressive_tail_instead_of_reading_2mib_upfront() {
        let root = std::env::temp_dir().join(format!("fleet-console-said-prog-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let cfg = root.join("cfg");
        let proj = cfg.join("projects/p");
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&proj).unwrap();
        let sid = "22222222-3333-4444-8555-666666666666";
        fs::write(
            root.join("seats/beta.json"),
            json!({"seat": "beta", "project": "demo", "session": sid, "config_home": cfg.to_string_lossy()}).to_string(),
        ).unwrap();
        // Build a 1.5 MiB transcript whose last 10 assistant turns sit inside the final 4 KiB.
        let pad = json!({"type": "user", "timestamp": "2026-12-24T01:00:00Z", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "Z".repeat(4000)}]}}).to_string() + "\n";
        let mut body = pad.repeat(380);
        for n in 0..10 {
            body.push_str(&json!({"type": "assistant", "timestamp": format!("2026-12-24T02:00:{n:02}Z"), "message": {"content": [{"type": "text", "text": format!("recent turn {n}")}]}}).to_string());
            body.push('\n');
        }
        fs::write(proj.join(format!("{sid}.jsonl")), body.as_bytes()).unwrap();
        let limits = ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
        let mut recs = vec![json!({"seat": "beta", "state": "Working", "program": "claude-code"})];
        let mark = fleetd_infra::proc::thread_read_mark();
        enrich_said(&mut recs, &root, &global, &limits, None, false);
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(recs[0]["said"]["text"], "recent turn 9");
        assert!(delta < 96 * 1024, "enrich_said should stop at 64 KiB when its newest words fit (< 96 KiB, got {delta} B)");
    }

    /// danger: reached-people: every signed-in draw of Chat looked through 924 folders for each of 36 agents, and he waited 379 ms
    #[test]
    fn a_draw_looks_for_a_transcript_once_and_still_reads_its_newest_words() {
        let root = std::env::temp_dir().join(format!("fleet-console-place-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        for dir in ["seats", "projects/a", "projects/b"] { fs::create_dir_all(root.join(dir)).unwrap(); }
        let limits = ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
        let session = |id: &str| fs::write(root.join("seats/beta.json"), json!({"seat": "beta", "session": id, "config_home": root}).to_string()).unwrap();
        let say = |at: &str, text: &str| fs::write(root.join(at), json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}).to_string() + "\n").unwrap();
        let draw = |known: bool| {
            let (before, mut recs) = (LOOKS.get(), vec![json!({"seat": "beta", "state": "listed"})]);
            enrich_said(&mut recs, &root, &root, &limits, None, known);
            (recs[0]["said"]["text"].as_str().map(str::to_owned), LOOKS.get() - before)
        };
        let words = |text: &str, looks: usize| (Some(text.to_owned()), looks);
        session("s-1");
        say("projects/a/s-1.jsonl", "one");
        assert_eq!(draw(true), words("one", 1));
        say("projects/a/s-1.jsonl", "one and two");
        assert_eq!(draw(true), words("one and two", 0), "the newest words, with no look");
        say("projects/b/s-1.jsonl", "three");
        fs::File::options().append(true).open(root.join("projects/a/s-1.jsonl")).unwrap().set_modified(UNIX_EPOCH).unwrap();
        assert_eq!((draw(false), draw(true)), (words("three", 1), words("three", 0)), "the Agents page's read finds it in its new folder");
        session("s-2");
        say("projects/a/s-2.jsonl", "a new session");
        assert_eq!(draw(true), words("a new session", 1));
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: enrich_said pins 64K+256K raw tails (including raw .jsonl.zst bytes of asleep seats) into FILE_CACHE and reparses every unchanged seat on every /seats build
    #[cfg(target_os = "linux")]
    #[test]
    fn enrich_said_caches_settled_results_without_pinning_file_cache_and_invalidates_on_append() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-console-said-cache-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let cfg = root.join("cfg");
        let proj = cfg.join("projects/p");
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&proj).unwrap();

        let pad = json!({"type": "user", "timestamp": "2026-12-24T01:00:00Z", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "Z".repeat(4000)}]}}).to_string() + "\n";
        let mut base_recs = Vec::new();
        for i in 0..6usize {
            let sid = format!("33333333-0000-4000-8000-0000000000{i:02}");
            let seat = format!("plain-{i}");
            fs::write(
                root.join(format!("seats/{seat}.json")),
                json!({"seat": seat, "project": "demo", "session": sid, "config_home": cfg.to_string_lossy()}).to_string(),
            ).unwrap();
            // Words sit past 64 KiB (so progressive tail escalates to 256 KiB).
            let mut body = json!({"type": "assistant", "timestamp": "2026-12-24T02:00:00Z", "message": {"content": [{"type": "text", "text": format!("hello from {seat}")}]}}).to_string() + "\n";
            body.push_str(&pad.repeat(24));
            fs::write(proj.join(format!("{sid}.jsonl")), body.as_bytes()).unwrap();
            base_recs.push(json!({"seat": seat, "state": "Working", "program": "claude-code"}));
        }
        // 6 asleep seats with 300 KiB .jsonl.zst blobs (previously pinned 64K + 256K = 320 KiB each = ~1.9 MiB in FILE_CACHE).
        let zst_blob = vec![0x28u8; 300 * 1024];
        for i in 0..6usize {
            let sid = format!("44444444-0000-4000-8000-0000000000{i:02}");
            let seat = format!("asleep-{i}");
            fs::write(
                root.join(format!("seats/{seat}.json")),
                json!({"seat": seat, "project": "demo", "session": sid, "config_home": cfg.to_string_lossy()}).to_string(),
            ).unwrap();
            fs::write(proj.join(format!("{sid}.jsonl.zst")), &zst_blob).unwrap();
            base_recs.push(json!({"seat": seat, "state": "Asleep", "program": "claude-proxy"}));
        }

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let limits = ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
        let mut cold = base_recs.clone();
        enrich_said(&mut cold, &root, &global, &limits, None, false);
        assert_eq!(cold[0]["said"]["text"], "hello from plain-0");
        assert!(cold[6]["said"]["why"].is_string(), "asleep raw zst keeps its existing why: {}", cold[6]["said"]);
        let t0 = proj.join("33333333-0000-4000-8000-000000000000.jsonl");
        let z0 = proj.join("44444444-0000-4000-8000-000000000000.jsonl.zst");
        assert!(!crate::backing::file_cache_contains(&t0), "enrich_said must not pin plain transcript tails into FILE_CACHE");
        assert!(!crate::backing::file_cache_contains(&z0), "enrich_said must not pin raw .jsonl.zst blobs into FILE_CACHE");
        assert!(
            fleetd_infra::heap::registered().iter().any(|r| r.owner == "console.sensors.said_cache"),
            "console.sensors.said_cache must be registered in fleetd_infra::heap::registered()"
        );

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..16 {
            let mut warm = base_recs.clone();
            enrich_said(&mut warm, &root, &global, &limits, None, false);
            assert_eq!(warm[0]["said"], cold[0]["said"]);
            assert_eq!(warm[6]["said"], cold[6]["said"]);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(warm_rchar < 64 * 1024, "16 warm enrich_said passes over 12 settled seats read {warm_rchar} B (expected < 64 KiB)");

        // Appending a new assistant turn invalidates immediately.
        let mut f = fs::OpenOptions::new().append(true).open(&t0).unwrap();
        writeln!(f, "{}", json!({"type": "assistant", "timestamp": "2026-12-24T03:00:00Z", "message": {"content": [{"type": "text", "text": "updated words"}]}})).unwrap();
        drop(f);
        let mut after = base_recs.clone();
        enrich_said(&mut after, &root, &global, &limits, None, false);
        assert_eq!(after[0]["said"]["text"], "updated words");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: revert: without it the per-fill transcript tail re-read returns unseen — the seats/capacity fill's read-rate lever.
    #[cfg(target_os = "linux")]
    #[test]
    fn enrich_said_holds_an_unsettled_transcript_by_stamp() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-console-said-unsettled-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let cfg = root.join("cfg");
        let proj = cfg.join("projects/p");
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&proj).unwrap();

        let sid = "55555555-0000-4000-8000-0000000000aa";
        fs::write(
            root.join("seats/gamma.json"),
            json!({"seat": "gamma", "project": "demo", "session": sid, "config_home": cfg.to_string_lossy()}).to_string(),
        ).unwrap();
        // Words ~200 KiB from the end, past the first 64 KiB step but inside the 256 KiB page tail, then
        // ~100 KiB more tool-result lines: one uncached said_of pays 64K + 256K — plain to see in rchar.
        let pad = json!({"type": "user", "timestamp": "2026-12-24T01:00:00Z", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "Z".repeat(4000)}]}}).to_string() + "\n";
        let mut body = pad.repeat(50);
        body.push_str(&json!({"type": "assistant", "timestamp": "2026-12-24T02:00:00Z", "message": {"content": [{"type": "text", "text": "hello from gamma"}]}}).to_string());
        body.push('\n');
        body.push_str(&pad.repeat(25));
        let tpath = proj.join(format!("{sid}.jsonl"));
        fs::write(&tpath, body.as_bytes()).unwrap();
        let size = fs::metadata(&tpath).unwrap().len();
        assert!(size > 256 * 1024, "the fixture transcript is {size} B");

        let limits = ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
        let recs = || vec![json!({"seat": "gamma", "state": "Working", "program": "claude-code"})];
        // Seconds old, inside the racy window — the state every live transcript is in on a fill.
        let mut first = recs();
        enrich_said(&mut first, &root, &global, &limits, None, false);
        assert_eq!(first[0]["said"]["text"], "hello from gamma", "{:?}", first[0]["said"]);

        // The next fill on the unchanged file pays no transcript read at all.
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..3 {
            let mut warm = recs();
            enrich_said(&mut warm, &root, &global, &limits, None, false);
            assert_eq!(warm[0]["said"], first[0]["said"]);
        }
        let held = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(u64::MAX);
        assert!(held < 48 * 1024, "repeat fills on an unchanged {size} B transcript read {held} B");

        // Control: an append moves the stamp and is read incrementally (delta only, not a full 64+256 KiB tail).
        let mut f = fs::OpenOptions::new().append(true).open(&tpath).unwrap();
        writeln!(f, "{}", json!({"type": "assistant", "timestamp": "2026-12-24T03:00:00Z", "message": {"content": [{"type": "text", "text": "updated words"}]}})).unwrap();
        drop(f);
        let mark = fleetd_infra::proc::thread_read_mark();
        let mut after = recs();
        enrich_said(&mut after, &root, &global, &limits, None, false);
        let reread = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(u64::MAX);
        assert!(reread < 16 * 1024, "incremental append read {reread} B (expected < 16 KiB)");
        assert_eq!(after[0]["said"]["text"], "updated words", "{:?}", after[0]["said"]);
        let _ = fs::remove_dir_all(&root);
    }

    // danger: revert: /seats and /home re-read 64-2048 KiB per active seat on every append when SAID_CACHE/STATUS_CACHE miss AppendProbe.
    #[cfg(target_os = "linux")]
    #[test]
    fn enrich_said_and_statuses_advance_incrementally_on_append_without_rereading_tail() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-console-said-inc-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (global, cfg) = (root.join("global"), root.join("cfg"));
        let proj = cfg.join("projects/p");
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&proj).unwrap();

        let sid = "66666666-0000-4000-8000-0000000000bb";
        fs::write(
            root.join("seats/delta.json"),
            json!({"seat": "delta", "project": "demo", "session": sid, "config_home": cfg.to_string_lossy()}).to_string(),
        ).unwrap();
        let pad = json!({"type": "user", "timestamp": "2026-12-24T01:00:00Z", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "Z".repeat(4000)}]}}).to_string() + "\n";
        let mut body = pad.repeat(30);
        body.push_str(&json!({"type": "assistant", "timestamp": "2026-12-24T02:00:00Z", "message": {"content": [{"type": "text", "text": "ACL91 // shipped slice | :o"}]}}).to_string());
        body.push('\n');
        body.push_str(&pad.repeat(30));
        let tpath = proj.join(format!("{sid}.jsonl"));
        fs::write(&tpath, body.as_bytes()).unwrap();

        let limits = ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
        let recs = || vec![json!({"seat": "delta", "state": "Working", "program": "claude-code"})];
        let mut first = recs();
        enrich_said(&mut first, &root, &global, &limits, None, false);
        assert_eq!(first[0]["said"]["text"], "ACL91 // shipped slice | :o");
        let st0 = statuses(&[("delta", "claude-code", ":o")], &root, &global, &limits);
        assert_eq!(st0[0]["status"], "shipped slice");

        // Append one tool_result line: both enrich_said and statuses must read only the delta (< 16 KiB), not 64+256 KiB.
        let mut f = fs::OpenOptions::new().append(true).open(&tpath).unwrap();
        f.write_all(pad.as_bytes()).unwrap();
        drop(f);
        let mark = fleetd_infra::proc::thread_read_mark();
        let mut next = recs();
        enrich_said(&mut next, &root, &global, &limits, None, false);
        let st1 = statuses(&[("delta", "claude-code", ":o")], &root, &global, &limits);
        let inc_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(u64::MAX);
        assert_eq!(next[0]["said"]["text"], "ACL91 // shipped slice | :o");
        assert_eq!(st1[0]["status"], "shipped slice");
        assert!(inc_bytes < 16 * 1024, "append of 1 tool_result read {inc_bytes} B across said+statuses (expected < 16 KiB)");

        // Append a new assistant line: incremental delta updates both immediately.
        let mut f = fs::OpenOptions::new().append(true).open(&tpath).unwrap();
        writeln!(f, "{}", json!({"type": "assistant", "timestamp": "2026-12-24T03:00:00Z", "message": {"content": [{"type": "text", "text": "ACL96 // newer status | :o"}]}})).unwrap();
        drop(f);
        let mark = fleetd_infra::proc::thread_read_mark();
        let mut upd = recs();
        enrich_said(&mut upd, &root, &global, &limits, None, false);
        let st2 = statuses(&[("delta", "claude-code", ":o")], &root, &global, &limits);
        let upd_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(u64::MAX);
        assert_eq!(upd[0]["said"]["text"], "ACL96 // newer status | :o");
        assert_eq!(st2[0]["status"], "newer status");
        assert!(upd_bytes < 16 * 1024, "append of 1 assistant line read {upd_bytes} B (expected < 16 KiB)");

        // Rewrite/truncate invalidates probe and reflects the rewritten content.
        fs::write(&tpath, format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-24T04:00:00Z", "message": {"content": [{"type": "text", "text": "ACL88 // rewritten | :o"}]}}))).unwrap();
        let mut rw = recs();
        enrich_said(&mut rw, &root, &global, &limits, None, false);
        let st3 = statuses(&[("delta", "claude-code", ":o")], &root, &global, &limits);
        assert_eq!(rw[0]["said"]["text"], "ACL88 // rewritten | :o");
        assert_eq!(st3[0]["status"], "rewritten");
        let _ = fs::remove_dir_all(&root);
    }
}
