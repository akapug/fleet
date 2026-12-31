//! What an agent says, read from its own transcript under the hub's project sealing: its newest words, its open lane's
//! exchanges, its status line, and where a live lane is followed from.

use crate::backing::{
    read_cached_append_tail_bytes, read_cached_bounded_bytes, read_json_document, whole_tail_lines,
    FileStamp, ReadError, ReadLimits,
};
use crate::byte_cache::ByteCache;
use crate::owner_reads::mask_dotted_email;
use crate::roster::epoch_secs;
use fleetd_infra::filecache::AppendProbe;
use fleetd_infra::fs::{open_no_follow, read_no_follow};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SEALED_ROW: &str = "a row from another project";
const TAIL_BYTES: u64 = 2 << 20;

struct SeatEntry {
    seat: String,
    project: Option<String>,
    room: Option<String>,
    session: Option<String>,
    config_home: Option<String>,
    /// Its whole record, where its program is OpenCode, whose own store holds what was said ([`own_talk`]).
    opencode: Option<Map<String, Value>>,
}

struct Scope {
    closed_seats: BTreeSet<String>,
    open_names: BTreeSet<String>,
    closed_names: BTreeSet<String>,
    roots: Vec<String>,
}

fn regular_meta(path: &Path) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.file_type().is_file().then_some(meta)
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

fn read_seat_records(root: &Path, limits: &ReadLimits) -> Result<(BTreeMap<String, SeatEntry>, u64), String> {
    let paths = crate::backing::record_paths(&root.join("seats"), limits.max_directory_records).map_err(|e| match e {
        ReadError::NotFound => "not found".to_owned(),
        ReadError::TooLarge => "source exceeds the configured record bound".into(),
        e => format!("read failed: {e}"),
    })?;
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
            session: str_field(&val, "session"),
            config_home: str_field(&val, "config_home"),
            opencode: val.as_object().filter(|r| fleetd_seats::recipe::program_row(r).is_some_and(|p| p.name == "opencode")).cloned(),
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
        return Scope { closed_seats: BTreeSet::new(), open_names, closed_names: BTreeSet::new(), roots: Vec::new() };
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
    Scope { closed_seats, open_names, closed_names, roots }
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

}

fn mask_emails(text: &str) -> String { each_email(text, mask_dotted_email) }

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

/// Where an agent's transcript was last found: for which session, and when it was looked for.
struct Place { session: String, path: Option<PathBuf>, looked: Instant }
/// By the agent's home and its name, so a new session takes the place of the one before it.
static PLACES: Mutex<BTreeMap<(String, String), Place>> = Mutex::new(BTreeMap::new());
/// How long "it is nowhere" stands before a page looks again.
const NOWHERE_STANDS: Duration = Duration::from_secs(30);
const NOWHERE: &str = "no readable regular transcript found for session";

/// [`seat_transcript`] for a page that shows many agents: the place it was found at last, while it stands there. A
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
    seat_transcript(entry)
}

#[cfg(test)]
thread_local! { static LOOKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn seat_transcript(entry: &SeatEntry) -> (Option<PathBuf>, Option<String>) {
    #[cfg(test)]
    LOOKS.with(|n| n.set(n.get() + 1));
    let Some(session) = entry.session.as_deref() else { return (None, Some("seat session UNKNOWN".into())) };
    if !session.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) { return (None, Some("seat session id is invalid".into())); }
    let Some(home) = entry.config_home.as_deref().map(Path::new).filter(|p| p.is_absolute()) else {
        return (None, Some("seat config home UNKNOWN".into()));
    };
    let Ok(path) = find_transcript(home, session, None) else { return (None, Some("no transcript found under config home".into())) };
    let place = Place { session: session.to_owned(), path: path.clone(), looked: Instant::now() };
    PLACES.lock().unwrap_or_else(|p| p.into_inner()).insert((home.display().to_string(), entry.seat.clone()), place);
    let why = path.is_none().then(|| NOWHERE.to_owned());
    (path, why)
}

/// Sessions bounds the walk and ranks by whole seconds then path. Sensors keeps the first exact tie.
pub(crate) fn find_transcript(home: &Path, session: &str, limit: Option<usize>) -> std::io::Result<Option<PathBuf>> {
    let dirs = fs::read_dir(home.join("projects"))?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for d in dirs.take(limit.unwrap_or(usize::MAX)).flatten() {
        let Some((cand, meta)) = fleetd_infra::transcript::in_folder(&d.path(), session) else { continue };
        let mut mt = meta.modified().unwrap_or(UNIX_EPOCH);
        if limit.is_some() { mt = UNIX_EPOCH + Duration::from_secs(mt.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()); }
        if best.as_ref().is_none_or(|(t, p)| mt > *t || (limit.is_some() && mt == *t && cand < *p)) { best = Some((mt, cand)); }
    }
    Ok(best.map(|(_, path)| path))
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
    (!said.is_empty()).then(|| (said.join("\n\n"), rec.get("timestamp").and_then(epoch_secs)))
}

/// What was typed to an agent, or handed to it as if typed: a prompt of its own, or one that waited in its queue while it
/// worked. `kind` is the word the transcript itself has for who typed it.
struct Typed { text: String, kind: Option<String>, mode: Option<String>, meta: bool, pictures: usize, at: Option<f64> }

/// The one reading of what was typed, for the seat's feed and for the exchanges of its lane. A tool's answer is none.
fn typed(rec: &Value) -> Option<Typed> {
    let at = rec.get("timestamp").and_then(epoch_secs);
    let (from, content, mode, at) = match rec.get("type").and_then(Value::as_str)? {
        "user" => (rec, rec.get("message")?.get("content")?, None, at),
        "attachment" => {
            let a = rec.get("attachment").filter(|a| a["type"] == "queued_command")?;
            (a, a.get("prompt")?, Some(str_field(a, "commandMode").unwrap_or_else(|| "prompt".into())), a.get("timestamp").and_then(epoch_secs).or(at))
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

/// The `[start, end)` of the whole lines in a tail read's `bytes`: `end` stops before a trailing
/// partial line, and a `cut` read's torn first line is skipped by [`whole_tail_lines`].
fn whole_lines_span(bytes: &[u8], cut: bool) -> (usize, usize) {
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    (end - whole_tail_lines(&bytes[..end], cut).len(), end)
}

/// An agent's newest words and the file byte offset where that line starts.
fn newest_said_at(bytes: &[u8], base_offset: u64, cut: bool, scope: &Scope) -> Option<(u64, Value)> {
    let (start, end) = whole_lines_span(bytes, cut);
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
        return Some((base_offset + line_start as u64, said_words(&text, at, scope)));
    }
    None
}

fn said_words(text: &str, at: Option<f64>, scope: &Scope) -> Value {
    let mut text = scope.screen(text);
    let over = text.len() > SAID_CAP;
    if over { text.truncate((0..=SAID_CAP).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0)); }
    json!({"text": text, "at": at, "cut": over})
}

/// How far past his words their answer is looked for, and what one step of the look reads.
const ANSWER_WITHIN: u64 = 8 << 20;
const ANSWER_STEP: usize = 512 << 10;

/// For words at a place in a transcript, how far it was read and their answer (null until it is there).
type Answers = HashMap<(PathBuf, u64, u64), (u64, Value)>;

/// A transcript only grows, so each part of it is read once.
static ANSWERS: Mutex<Option<Answers>> = Mutex::new(None);

/// What each agent answered to the words he last typed at its pane, by its lane: the first words after them that ended a turn
/// and say more than its status line. Its newest words are about whatever it did since. Only the transcript the agent has now is read.
pub(crate) fn answers(wrote: &HashMap<String, crate::chat::Wrote>, days: f64, root: &Path, global: &Path, limits: &ReadLimits) -> HashMap<String, Value> {
    let Ok((members, _)) = read_seat_records(root, limits) else { return HashMap::new() };
    let scope = build_scope(root, global, limits, &members);
    let (sfp, oldest) = (scope_fingerprint(&scope), UtcTimestamp::now().map_or(0.0, |n| n.as_unix_f64()) - days * 86_400.0);
    let held = ANSWERS.lock().unwrap_or_else(|p| p.into_inner()).take().unwrap_or_default();
    let (mut keep, mut out) = (Answers::new(), HashMap::new());
    for entry in members.values() {
        let lane = fleetd_chat::store::dm_room(&entry.seat).to_lowercase();
        let Some(w) = wrote.get(&lane) else { continue };
        let (Some((file, start)), Some(asked)) = (&w.place, fleetd_infra::time::parse_ts_epoch(&w.at).filter(|at| *at >= oldest)) else { continue };
        let Some(path) = own_transcript(entry, "its program", &scope, known_transcript).ok().filter(|p| plain(p)) else { continue };
        // The record names it through the home he typed in, the seat through its own: links to one folder.
        if fs::canonicalize(&path).ok() != fs::canonicalize(file).ok() { continue; }
        let key = (path, *start, sfp);
        let (mut to, mut said) = held.get(&key).cloned().unwrap_or((*start, Value::Null));
        let mut step = ANSWER_STEP;
        while said.is_null() && to + step as u64 <= start + ANSWER_WITHIN {
            let Some(bytes) = open_regular_no_follow(&key.0).and_then(|(mut file, _)| read_delta_bytes(&mut file, to, step)) else { break };
            let whole = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
            said = parse_jsonl_lines(&bytes[..whole], false).filter(|line| may_hold_words(line)).find_map(|line| {
                let rec: Value = serde_json::from_slice(line).ok()?;
                let (text, at) = words_in(&rec).filter(|(text, at)| rec["message"]["stop_reason"] == "end_turn" && at.is_some_and(|at| at > asked) && fleetd_infra::statusline::is_reply(text))?;
                Some(said_words(&text, at, &scope))
            }).unwrap_or(Value::Null);
            to += whole as u64;
            if bytes.len() < step { break; }
            // One line longer than the step: a picture.
            if whole == 0 { step *= 2; }
        }
        if !said.is_null() { out.insert(lane, said.clone()); }
        keep.insert(key, (to, said));
    }
    *ANSWERS.lock().unwrap_or_else(|p| p.into_inner()) = Some(keep);
    out
}

/// [`seat_transcript`], or [`known_transcript`].
type Find = fn(&SeatEntry) -> (Option<PathBuf>, Option<String>);

const NO_TRANSCRIPT: &str = "keeps no transcript this page can read";

/// What `seat`'s window shows, as a page may show it: no control character, and then masked and sealed as its own words
/// are. A screen wrapped by its pane is read line by line, so a secret broken over two rows is not found.
pub(crate) fn screened(seat: &str, text: &str, root: &Path, global: &Path, limits: &ReadLimits) -> Result<String, String> {
    let (members, _) = read_seat_records(root, limits).map_err(|why| format!("seat records: {why}"))?;
    let scope = build_scope(root, global, limits, &members);
    if scope.is_seat_closed(seat) { return Err("sealed: it belongs to a project outside this page's".into()); }
    Ok(scope.screen(&fleetd_infra::text::dsan(text)))
}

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

/// What was said in the session of an agent whose program is OpenCode: the lines of a transcript, as [`words_in`] and [`typed`] read
/// them, whether earlier ones are not here, and the mark a [`Follow`] goes on from. None for another program's, for a closed one, and
/// for one whose record names no session.
fn own_talk(entry: &SeatEntry, scope: &Scope, global: &Path) -> Option<Result<(Vec<u8>, bool, u64), String>> {
    let store = fleetd_seats::opencodestore::store_of(global, &entry.seat, entry.opencode.as_ref()?).filter(|_| !scope.is_seat_closed(&entry.seat))?;
    let session = entry.session.as_ref()?;
    // An agent that never ran has none yet.
    if !store.exists() { return Some(Ok((Vec::new(), false, 0))); }
    Some(fleetd_seats::opencodestore::talk(&store, session).map_err(|_| "its program's own store did not read".to_owned()).map(|talk| {
        let mut lines = Vec::new();
        for s in &talk.spoke {
            let line = if s.agent {
                json!({"type": "assistant", "timestamp": s.at, "message": {"content": [{"type": "text", "text": s.text}], "stop_reason": if s.ended { "end_turn" } else { "tool_use" }}})
            } else {
                json!({"type": "user", "timestamp": s.at, "message": {"content": s.text}})
            };
            lines.extend_from_slice(line.to_string().as_bytes());
            lines.push(b'\n');
        }
        (lines, talk.earlier, talk.mark)
    }))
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

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SaidIncremental {
    probe: AppendProbe,
    said_line_start: Option<u64>,
}

/// One held answer of a transcript: the file state its read proved, the answer, and the append probe of the end it read to.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct HeldEntry<I> {
    tick: u64,
    stamp: FileStamp,
    val: Value,
    inc: Option<I>,
}

pub(crate) type SaidEntry = HeldEntry<SaidIncremental>;
type SaidKey = (PathBuf, u64, u64);

/// What a front holds of the transcripts it read, keyed and stamped: the answer serves while its file stands as it was
/// read, the append probe serves a file that has grown since, and the longest unused goes at the cap. The order and the
/// cap are `crate::byte_cache::ByteCache`'s now; `tick` only feeds the stamp the kept entries carry between fronts.
struct HeldCache<K, I>
where
    K: Clone + Eq + std::hash::Hash,
{
    tick: u64,
    entries: ByteCache<K, HeldEntry<I>>,
}

impl<K: Clone + Eq + std::hash::Hash, I: Clone> HeldCache<K, I> {
    fn new(max: usize) -> Self {
        // The cap was always a count; no byte bound was ever kept here.
        Self { tick: 0, entries: ByteCache::new(max, usize::MAX) }
    }

    /// The answer held for `key` while its file stands at `stamp`, the entry marked as used.
    fn hit(&mut self, key: &K, stamp: FileStamp) -> Option<Value> {
        if self.entries.peek(key)?.stamp != stamp { return None; }
        self.entries.get(key).map(|e| e.val.clone())
    }

    /// The value and append probe held at another stamp, for a file that has grown past them.
    fn grew(&self, key: &K, stamp: FileStamp) -> Option<(Value, I)> {
        let held = self.entries.peek(key)?;
        if held.stamp == stamp { return None; }
        Some((held.val.clone(), held.inc.clone()?))
    }

    /// Hold what a read proved at `stamp`; the entry just put in is the last to go at the cap.
    fn put(&mut self, key: K, stamp: FileStamp, val: Value, inc: Option<I>) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        // The byte count bounds nothing here; it is the entry's own size as a floor for the census.
        self.entries.insert(key, HeldEntry { tick, stamp, val, inc }, std::mem::size_of::<HeldEntry<I>>());
    }

    /// One entry a previous front kept, whole as it was serialized.
    fn hold(&mut self, key: K, entry: HeldEntry<I>) {
        self.entries.insert(key, entry, std::mem::size_of::<HeldEntry<I>>());
    }
}

/// The agents' newest words with the state of the file each was read in, for the next front (roster.rs rules_kept).
pub(crate) fn said_kept() -> Value { said_cache().lock().map_or(Value::Null, |c| json!(c.entries.iter().collect::<Vec<_>>())) }

pub(crate) fn hold_said(kept: Vec<(SaidKey, SaidEntry)>) {
    if let Ok(mut c) = said_cache().lock() {
        for (key, entry) in kept.into_iter().take(SAID_CACHE_MAX_ENTRIES) {
            c.hold(key, entry);
        }
    }
}

static SAID_CACHE: OnceLock<Mutex<HeldCache<SaidKey, SaidIncremental>>> = OnceLock::new();

fn said_cache() -> &'static Mutex<HeldCache<SaidKey, SaidIncremental>> {
    SAID_CACHE.get_or_init(|| Mutex::new(HeldCache::new(SAID_CACHE_MAX_ENTRIES)))
}

type OffsetValue = (u64, Value);

#[derive(Clone)]
struct StatusIncremental {
    probe: AppendProbe,
    found: Newest,
}

type StatusKey = (PathBuf, u64, String, u64);

static STATUS_CACHE: OnceLock<Mutex<HeldCache<StatusKey, StatusIncremental>>> = OnceLock::new();

fn status_cache() -> &'static Mutex<HeldCache<StatusKey, StatusIncremental>> {
    STATUS_CACHE.get_or_init(|| Mutex::new(HeldCache::new(STATUS_CACHE_MAX_ENTRIES)))
}

/// The append probe of a full read's end: the last complete line of the bytes it read, on a plain transcript that still
/// stands at the stamp the read started from. None for a file that is not a plain transcript, or that moved meanwhile.
fn probe_of_read(path: &Path, st: FileStamp, last_read: Option<(usize, Option<usize>)>) -> Option<AppendProbe> {
    if !plain(path) { return None; }
    last_read.and_then(|(read_len, last_nl)| {
        let nl = last_nl?;
        let complete_end = st.len.saturating_sub(read_len as u64) + nl as u64 + 1;
        let (mut file, fstamp) = open_regular_no_follow(path)?;
        if fstamp != st { return None; }
        AppendProbe::capture(&mut file, st, complete_end).ok()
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
fn said_of(entry: &SeatEntry, program: &str, scope: &Scope, global: &Path, limits: &ReadLimits, find: Find) -> Value {
    match own_talk(entry, scope, global) {
        Some(Err(why)) => return json!({"why": why}),
        // One that has said nothing there is as one with no transcript to read: its own page shows its posts ([`own_posts`]).
        Some(Ok((lines, ..))) => if let Some((_, said)) = newest_said_at(&lines, 0, false, scope) { return said },
        None => {}
    }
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
        if let Some(val) = said_cache().lock().ok().and_then(|mut c| c.hit(&key, st)) { return val; }
        if plain(&path) { cached_inc = said_cache().lock().ok().and_then(|c| c.grew(&key, st)); }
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
                            if let Ok(mut c) = said_cache().lock() { c.put(key, post_stamp, out.clone(), new_inc); }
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
            let inc = probe_of_read(&path, st, last_read).map(|probe| SaidIncremental { probe, said_line_start: found_line_start });
            if let Ok(mut c) = said_cache().lock() { c.put(key, st, out.clone(), inc); }
        }
    }
    out
}

fn no_talk() -> Value { json!({"why": "it wrote no words in its session lately"}) }

fn no_words(read: usize) -> Value { json!({"why": format!("it wrote no words in the newest {} KB of its transcript", read.div_ceil(1024))}) }

/// `said` for the agent whose lane is open: [`said_of`] with `turns`, the newest first ([`recent_turns`]), `turns_earlier`,
/// whether an earlier one is not here, and `read_to`, where a [`Follow`] goes on.
pub(crate) fn lane_said(seat: &str, root: &Path, global: &Path, limits: &ReadLimits) -> Value {
    let members = match read_seat_records(root, limits) { Ok((members, _)) => members, Err(why) => return json!({"why": format!("seat records: {why}")}) };
    let scope = build_scope(root, global, limits, &members);
    let Some(entry) = members.get(seat) else { return json!({"why": "it has no seat record to find its transcript by"}) };
    // The newest answer is the agent's own newest words: a turn written to it is not an answer.
    let told = |turns: Vec<Value>, over: bool, read_to: Option<u64>| {
        let newest = turns.iter().find(|t| t["kind"] == "said")?;
        Some(json!({"text": newest["text"], "at": newest["at"], "cut": newest["cut"] == json!(true), "turns": turns, "turns_earlier": over, "read_to": read_to}))
    };
    if let Some(talk) = own_talk(entry, &scope, global) {
        let (lines, earlier, mark) = match talk { Ok(talk) => talk, Err(why) => return json!({"why": why}) };
        let (turns, over, _) = recent_turns(&lines, false, &scope);
        return told(turns, over || earlier, Some(mark)).unwrap_or_else(|| { let mut none = no_talk(); none["read_to"] = json!(mark); none });
    }
    let path = match own_transcript(entry, "its program", &scope, seat_transcript) { Ok(path) => path, Err(why) => return json!({"why": why}) };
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
            return told(turns, over, read_to).unwrap_or_else(|| no_words(bytes.len()));
        }
        // One lane alone reads this far back, and only while what every page reads holds too few exchanges.
        step = TAIL_BYTES;
    }
}

/// A transcript its session still writes; a packed one no longer grows.
fn plain(path: &Path) -> bool { path.extension().is_some_and(|e| e == "jsonl") }

/// How much of new transcript one look reads; past it there are words for certain.
const FOLLOW_MAX: u64 = 1 << 20;

/// An open lane's place in its agent's own transcript, or in the talk of its program's store.
pub(crate) enum Follow { File { path: PathBuf, at: u64 }, Talk { store: PathBuf, session: String, at: u64 } }

/// Follow the transcript of the agent that owns `lane`, from `at`. None for a sealed agent, and for one without a transcript
/// that grows. The seat records are read here and never again: a new session is found when the page asks anew.
pub(crate) fn follow(lane: &str, at: u64, root: &Path, global: &Path, limits: &ReadLimits) -> Option<Follow> {
    let (members, _) = read_seat_records(root, limits).ok()?;
    let entry = members.values().find(|e| fleetd_chat::store::dm_room(&e.seat) == lane)?;
    if build_scope(root, global, limits, &members).is_seat_closed(&entry.seat) { return None; }
    if let Some(store) = entry.opencode.as_ref().and_then(|record| fleetd_seats::opencodestore::store_of(global, &entry.seat, record)) {
        return Some(Follow::Talk { store, session: entry.session.clone()?, at });
    }
    seat_transcript(entry).0.filter(|p| plain(p)).map(|path| Follow::File { path, at })
}

impl Follow {
    /// Whether somebody's words were written since the last look. One stat when nothing was, else only what is new is read:
    /// a tool that answers is no reason to draw the page again.
    pub(crate) fn spoke(&mut self) -> bool {
        let (path, place) = match self {
            // A store that does not read says nothing new, and the next look asks it again.
            Self::Talk { store, session, at } => return fleetd_seats::opencodestore::talk(store, session).is_ok_and(|talk| std::mem::replace(at, talk.mark) != talk.mark),
            Self::File { path, at } => (path, at),
        };
        let Some(len) = regular_meta(path).map(|m| m.len()) else { return false };
        if len == *place { return false; }
        if len < *place || len - *place > FOLLOW_MAX { *place = len; return true; }
        let mut new = Vec::new();
        // fail-open-allow: a look that did not read says nothing new and keeps its place, so the next one reads it again
        let read = fs::File::open(&*path).and_then(|mut f| {
            use std::io::{Read, Seek};
            f.seek(std::io::SeekFrom::Start(*place))?;
            f.take(len - *place).read_to_end(&mut new)
        });
        let Some(end) = read.ok().and_then(|_| new.iter().rposition(|&b| b == b'\n')) else { return false };
        *place += end as u64 + 1;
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

/// How many ended turns are looked through for what an agent said to him.
const TURNS_BACK: usize = 8;

/// What the end of a transcript holds, each with the place of its line: the newest status line (`{status, at}`), the newest
/// words (`{text, at}`), and how the newest turns ended, newest first: `{text, at, cut}` without the status line, null for one
/// that said no more than that.
#[derive(Clone, Default)]
struct Newest { status: Option<OffsetValue>, text: Option<OffsetValue>, ends: Vec<OffsetValue> }

impl Newest {
    fn read(bytes: &[u8], base_offset: u64, cut: bool, face: &str, scope: &Scope) -> Self {
        let holds = |line: &[u8], word: &str| std::str::from_utf8(line).is_ok_and(|l| l.contains(word));
        let (start, end) = whole_lines_span(bytes, cut);
        let mut found = Self::default();
        let mut cursor = end;
        while cursor > start && (found.status.is_none() || found.ends.len() < TURNS_BACK) {
            let line_end = cursor - 1;
            let line_start = bytes[start..line_end]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(start, |p| start + p + 1);
            let line = &bytes[line_start..line_end];
            cursor = line_start;
            if line.is_empty() { continue; }
            // Only a line that can hold what is still looked for is worth reading.
            let ends = found.ends.len() < TURNS_BACK && holds(line, "\"end_turn\"");
            if !ends && (found.status.is_some() || !holds(line, if found.text.is_some() { "ACL" } else { "\"assistant\"" })) { continue; }
            let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
            let Some((text, at)) = words_in(&rec) else { continue };
            let (text, off) = (scope.screen(&text), base_offset + line_start as u64);
            if found.status.is_none() {
                match status_in(&text, face) {
                    Some(status) => found.status = Some((off, json!({"status": status, "at": at}))),
                    None => { found.text.get_or_insert_with(|| (off, json!({"text": text, "at": at}))); }
                }
            }
            if ends && rec["message"]["stop_reason"] == "end_turn" {
                let said = text.lines().filter(|l| !fleetd_infra::statusline::is(l)).collect::<Vec<_>>().join("\n");
                found.ends.push((off, if fleetd_infra::statusline::is_reply(&said) { said_words(said.trim(), at, scope) } else { Value::Null }));
            }
        }
        found
    }

    /// With what stood before it, in a transcript that is `len` long now.
    fn over(self, older: Self, len: u64) -> Self {
        let near = |(off, _): &OffsetValue| line_visible_in_tail(*off, len, TAIL_BYTES);
        Self {
            status: self.status.or(older.status).filter(near),
            text: self.text.or(older.text).filter(near),
            ends: self.ends.into_iter().chain(older.ends).filter(near).take(TURNS_BACK).collect(),
        }
    }

    /// The status line, else the newest words, else `{why}`; `answers` beside it are the turns that ended with more.
    fn told(&self, cut: bool) -> Value {
        let why = || json!({"why": if cut { "it wrote no words lately" } else { "it wrote no words yet" }});
        let mut told = self.status.as_ref().or(self.text.as_ref()).map_or_else(why, |(_, said)| said.clone());
        let answers: Vec<&Value> = self.ends.iter().map(|(_, said)| said).filter(|said| !said.is_null()).collect();
        if !answers.is_empty() { told["answers"] = json!(answers); }
        told
    }
}

fn status_of(path: &Path, near_cap: u64, face: &str, scope: &Scope, sfp: u64) -> Value {
    let key = (path.to_path_buf(), near_cap, face.to_owned(), sfp);
    let stamp = FileStamp::of_file(path);
    let mut cached_inc: Option<StatusIncremental> = None;
    if let Some(st) = stamp {
        if let Some(val) = status_cache().lock().ok().and_then(|mut c| c.hit(&key, st)) { return val; }
        if plain(path) { cached_inc = status_cache().lock().ok().and_then(|c| c.grew(&key, st)).map(|(_, inc)| inc); }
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
                        let found = Newest::read(&buf, inc.probe.read_to, false, face, scope).over(inc.found, post_stamp.len);
                        let out = found.told(post_stamp.len > TAIL_BYTES);
                        if FileStamp::of_file(path) == Some(post_stamp) {
                            let new_inc = (new_complete_end > 0)
                                .then(|| AppendProbe::capture(&mut file, post_stamp, new_complete_end).ok())
                                .flatten()
                                .map(|probe| StatusIncremental { probe, found });
                            if let Ok(mut c) = status_cache().lock() { c.put(key, post_stamp, out.clone(), new_inc); }
                        }
                        return out;
                    }
                }
            }
        }
    }

    // Progressive tail via read_no_follow (avoiding FILE_CACHE churn): 64 KiB -> near_cap -> TAIL_BYTES.
    let (mut found, mut last_cut, mut last_read, mut prev_step) = (Newest::default(), false, None, 0u64);
    for step in [SAID_TAIL_INITIAL.min(near_cap), near_cap, TAIL_BYTES] {
        if step <= prev_step { continue; }
        prev_step = step;
        let (bytes, cut) = match read_no_follow(path, step, true) {
            Ok(read) => read,
            Err(e) if e.kind() == ErrorKind::NotFound => return json!({"why": "its transcript vanished before it was read"}),
            Err(why) => return json!({"why": format!("its transcript did not read: {why}")}),
        };
        last_cut = cut;
        let base_off = stamp.map_or(0, |st| st.len.saturating_sub(bytes.len() as u64));
        last_read = Some((bytes.len(), bytes.iter().rposition(|&b| b == b'\n')));
        found = Newest::read(&bytes, base_off, cut, face, scope);
        // The longest look is for one that ended its newest turns with little.
        let enough = found.ends.len() >= TURNS_BACK || step >= near_cap && found.ends.iter().any(|(_, said)| !said.is_null());
        if !cut || found.status.is_some() && enough { break; }
    }
    let out = found.told(last_cut);

    if let Some(st) = stamp {
        if FileStamp::of_file(path) == Some(st) {
            let inc = probe_of_read(path, st, last_read).map(|probe| StatusIncremental { probe, found });
            if let Ok(mut c) = status_cache().lock() { c.put(key, st, out.clone(), inc); }
        }
    }
    out
}

/// What each of `seats` (its name, its program and its face) last said has changed, and what it ended its turns with, by [`Newest`]; or `{why}`.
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
            None => !matches!(state, "" | "Unknown" | "Archived" | "Gone" | "Retired" | fleetd_seats::state::NOT_STARTED),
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
                    let mut said = said_of(entry, &program, scope, global, limits, if known { known_transcript } else { seat_transcript });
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

fn parse_jsonl_lines(bytes: &[u8], cut: bool) -> impl DoubleEndedIterator<Item = &[u8]> {
    let (start, end) = whole_lines_span(bytes, cut);
    bytes[start..end].split(|&b| b == b'\n').filter(|l| !l.is_empty())
}

#[cfg(test)]
mod asked_speaker_tests {
    use super::*;

    /// The turn record carries the kind the transcript itself names, so the page can label the speaker by the record's
    /// own word; the machine rows a notice never reach the turns at all.
    #[test]
    fn a_turn_carries_the_kind_the_transcript_names() {
        let scope = Scope { closed_seats: BTreeSet::new(), open_names: BTreeSet::new(), closed_names: BTreeSet::new(), roots: Vec::new() };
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
        let scope = Scope { closed_seats: BTreeSet::new(), open_names: BTreeSet::new(), closed_names: BTreeSet::new(), roots: Vec::new() };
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

    #[test]
    fn one_cache_holds_an_answer_while_its_file_stands_and_drops_the_oldest_tick() {
        let mut cache: HeldCache<String, u32> = HeldCache::new(2);
        let at = |len: u64| FileStamp { len, ..FileStamp::default() };
        let key = |name: &str| name.to_owned();
        cache.put(key("a"), at(10), json!("one"), Some(1));
        cache.put(key("b"), at(20), json!("two"), Some(2));
        assert_eq!(cache.hit(&key("a"), at(10)), Some(json!("one")), "a file that stands serves what it was read at");
        assert_eq!(cache.grew(&key("b"), at(21)), Some((json!("two"), 2)), "a file that grew hands back its probe");
        assert!(cache.grew(&key("a"), at(10)).is_none(), "a file that stands has nothing to grow from");
        cache.put(key("c"), at(30), json!("three"), None);
        assert_eq!(cache.hit(&key("b"), at(20)), None, "the cap dropped the oldest tick, b, and a was hit since");
        assert_eq!(cache.hit(&key("a"), at(10)), Some(json!("one")), "a is held still");
        assert_eq!(cache.hit(&key("c"), at(31)), None, "a moved stamp is read again, not served");
    }
}
