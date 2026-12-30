
use super::block::{self as meldblock};
use super::{cases, converge, coordinate, meeting, standing};
use crate::agreement::{self, RoomRecord};
use crate::landing::{self, Landing};
use crate::postop::{Poster, Refused};
use crate::render::{Line, Row};
use crate::rows::read_checked;
use crate::store::{seat_key, slug, ChatStore};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::shell::is_py_space as py_space;

type R<T> = Result<T, Refused>;

mod contests;
mod help;
mod pack;
mod pair;
mod stallwake;
mod verdict;
pub use stallwake::Watch;
pub(crate) use stallwake::UNTIL as MELD_UNTIL;
/// `review(tip, peers)`: each peer's review eligibility (the seat domain's answer).
pub type Review<'a> = &'a dyn Fn(&str, &[String]) -> BTreeMap<String, Value>;
/// The rows one call showed or claims: (index, the lines that showed it, or None for a row read silently).
type Seen = Vec<(usize, Option<String>)>;
/// Peers grouped by the one reason they share.
type ByReason = Vec<(String, Vec<String>)>;

pub const MARKERS: [&str; 4] = ["YIELD", "HOLD", "DONE", "ABORT"];
pub const EXIT_NOTHING: i64 = 3;
pub const EXIT_ABORT: i64 = 4;
const SUBMIT: &str = "MELD SUBMIT";
const STATUS_WINDOW_H: i64 = 24;
const EVERY_VERB: [&str; 5] = ["--seat", "--room", "--wait", "-h", "--help"];

// ---------------------------------------------------------------------------------------------------------------- text

fn texts() -> &'static Map<String, Value> {
    static TEXT: OnceLock<Map<String, Value>> = OnceLock::new();
    TEXT.get_or_init(|| serde_json::from_str(include_str!("meld.json")).expect("meld.json is a JSON object"))
}

type Kw<'a> = &'a [(&'a str, String)];

/// Python's `template % dict`: `%(name)s` and `%(name)d` take the named value, `%%` is a percent sign.
fn fmt(tpl: &str, kw: Kw) -> String {
    let mut out = String::new();
    let mut rest = tpl;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        if let Some(after) = tail.strip_prefix('%') {
            out.push('%');
            rest = after;
        } else if let Some(named) = tail.strip_prefix('(') {
            let close = named.find(')').unwrap_or(named.len());
            let name = &named[..close];
            out.push_str(kw.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str()).unwrap_or(""));
            rest = named.get(close + 2..).unwrap_or("");
        } else {
            out.push('%');
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// What this door prints for `key`: its lines (a meld.json list, or one line).
fn tl(key: &str, kw: Kw) -> Vec<String> {
    match texts().get(key) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(|s| fmt(s, kw)).collect(),
        Some(Value::String(s)) => vec![fmt(s, kw)],
        _ => vec![key.to_string()],
    }
}

fn t(key: &str, kw: Kw) -> String {
    tl(key, kw).join("\n")
}

fn t_next(key: &str, kw: Kw) -> String {
    let tpl = texts().get("next_step").and_then(|n| n.get(key)).and_then(Value::as_str).unwrap_or(key);
    fmt(tpl, kw)
}

fn refused(text: String) -> Refused {
    Refused { text, rc: 2 }
}

fn refuse(via: &str, key: &str, kw: Kw) -> Refused {
    refused(format!("fleet chat {via}: {}", t(key, kw)))
}

fn kv(k: &'static str, v: impl ToString) -> (&'static str, String) {
    (k, v.to_string())
}

pub fn usage(via: &str) -> String {
    t("usage", &[kv("via", via), kv("outcome", meldblock::OUTCOME_LINE), kv("agree", meldblock::agree_command("ROOM", "SHA", true, &[]))])
}

// -------------------------------------------------------------------------------------------------------- python words

fn word_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn cf(s: &str) -> String {
    s.to_lowercase()
}

/// names._sentence_safe: a seat name as a sentence may quote it.
fn safe(s: &str) -> String {
    crate::render::launder(s)
}

fn names(xs: &[String], sep: &str) -> String {
    xs.iter().map(|x| safe(x)).collect::<Vec<_>>().join(sep)
}

fn pinned<'a>(xs: impl IntoIterator<Item = &'a String>) -> String {
    xs.into_iter().map(|x| safe(x)).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
}

fn at_names(xs: &[String]) -> String {
    xs.iter().map(|x| format!("@{}", safe(x))).collect::<Vec<_>>().join(", ")
}

fn has(names: &[String], seat: &str) -> bool {
    names.iter().any(|x| cf(x) == cf(seat))
}

fn sorted(xs: &BTreeSet<String>) -> Vec<String> {
    xs.iter().cloned().collect()
}

fn digits_at(s: &str, from: usize) -> Option<(i64, usize)> {
    let run = s[from..].bytes().take_while(u8::is_ascii_digit).count();
    (run > 0).then(|| (s[from..from + run].parse().unwrap_or(i64::MAX), from + run))
}

/// A run of `[\w.-]` (or with `extra`) at `from`: its end.
fn name_run(s: &str, from: usize, extra: &str) -> usize {
    from + s[from..].chars().take_while(|&c| word_char(c) || c == '.' || c == '-' || extra.contains(c)).map(char::len_utf8).sum::<usize>()
}

/// `_EPOCH_RE.match`: `\A(?:@[\w.-]+\s+)*\[MELD(?:-INVITE)? e:(\d+)\]`.
fn epoch_stamp(text: &str) -> Option<i64> {
    let mut t = text.trim_start_matches(py_space);
    while let Some(rest) = t.strip_prefix('@') {
        let end = rest.chars().take_while(|c| word_char(*c) || matches!(c, '.' | '-' | '_')).count();
        if end == 0 {
            break;
        }
        let after = &rest[end..];
        t = match after.strip_prefix(' ') {
            Some(next) => next.trim_start_matches(py_space),
            None => break,
        };
    }
    let mut j = t.strip_prefix("[MELD").map(|_| 5)?;
    if t[j..].starts_with("-INVITE") {
        j += 7;
    }
    let j = j + t[j..].strip_prefix(" e:").map(|_| 3)?;
    let (n, end) = digits_at(t, j)?;
    t[end..].starts_with(']').then_some(n)
}

/// `_READY_RE.search`: `\bREADY:(\d+)\b`.
fn ready_stamp(text: &str) -> Option<i64> {
    text.match_indices("READY:").find_map(|(i, _)| {
        if text[..i].chars().next_back().is_some_and(word_char) {
            return None;
        }
        let (n, end) = digits_at(text, i + 6)?;
        (!text[end..].chars().next().is_some_and(word_char)).then_some(n)
    })
}

/// `_MARKER_RE.search`: `\[(YIELD|HOLD|DONE|ABORT)\]\s*$`.
fn floor_marker(text: &str) -> Option<&'static str> {
    let t = text.trim_end_matches(py_space);
    MARKERS.into_iter().find(|m| t.ends_with(&format!("[{m}]")))
}

/// `_SEED_RE.match`: `\A\s*\[MELD e:(\d+)\] PROBLEM: `.
fn seed_stamp(text: &str) -> Option<i64> {
    let t = text.trim_start_matches(py_space);
    let (n, end) = digits_at(t, t.strip_prefix("[MELD e:").map(|_| 8)?)?;
    t[end..].starts_with("] PROBLEM: ").then_some(n)
}

/// `re.findall(r"convener=([\w.-]+) invited=", text)`.
fn conveners(text: &str) -> Vec<String> {
    text.match_indices("convener=")
        .filter_map(|(i, _)| {
            let start = i + 9;
            let end = name_run(text, start, "");
            (end > start && text[end..].starts_with(" invited=")).then(|| text[start..end].to_string())
        })
        .collect()
}

/// `_INVITED_RE`: `convener=[\w.-]+ invited=([\w.,-]+)(?= cap=\d| \|)`.
fn invited(seed: &str) -> Vec<String> {
    for (i, _) in seed.match_indices("convener=") {
        let end = name_run(seed, i + 9, "");
        let Some(at) = (end > i + 9).then(|| seed[end..].strip_prefix(" invited=")).flatten() else { continue };
        let start = seed.len() - at.len();
        let stop = name_run(seed, start, ",");
        let rest = &seed[stop..];
        let capped = rest.strip_prefix(" cap=").is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
        if stop > start && (rest.starts_with(" |") || capped) {
            return seed[start..stop].split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
        }
    }
    Vec::new()
}

/// The seat a `[MELD-LEFT]` row names: the `seat=` value after the mark, a ` [\w.-]` run (the leave post is
/// `@<seat> [MELD-LEFT] seat=<seat>`; the run ends at the first whitespace, `|` or other non-name byte).
fn left_seat(text: &str) -> Option<String> {
    let at = text.find("[MELD-LEFT]")? + "[MELD-LEFT]".len();
    let at = text[at..].find("seat=").map(|i| at + i + "seat=".len())?;
    let end = name_run(text, at, "");
    (end > at).then(|| text[at..end].to_string())
}

/// `pk.AtToken([A-Za-z0-9._-]{1,64})`: each `@name` not glued to a name before it.
fn at_tokens(text: &str) -> Vec<String> {
    let cs: Vec<char> = text.chars().collect();
    let name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let (mut out, mut pos) = (Vec::new(), 0);
    while let Some(at) = (pos..cs.len()).find(|&i| cs[i] == '@') {
        let start = at + 1;
        let mut j = start;
        while j < cs.len() && j - start < 64 && name(cs[j]) {
            j += 1;
        }
        if j == start || (at > 0 && name(cs[at - 1])) {
            pos = at + 1;
            continue;
        }
        out.push(cs[start..j].iter().collect());
        pos = j;
    }
    out
}

fn rows_text(m: &Row, key: &str) -> String {
    m.get(key).map(crate::render::py_str).unwrap_or_default()
}

fn now_s() -> i64 {
    crate::readop::now_epoch()
}

// ------------------------------------------------------------------------------------------------------------ the room

/// One row that says something: (sender, text, epoch, READY's epoch, marker), as `_parse` reads it.
#[derive(Clone, Debug)]
struct Said {
    from: String,
    text: String,
    epoch: Option<i64>,
    ready: Option<i64>,
    marker: Option<&'static str>,
}

/// `_parse`: a foreign row says nothing here, and a quoted DONE in a plain post is no close the door sealed.
fn parse(m: &Row) -> Option<Said> {
    if m.get("foreign").is_some_and(|f| !f.is_null()) || crate::render::truthy(m.get("react")) {
        return None;
    }
    let text = m.get("text").and_then(Value::as_str).unwrap_or("");
    let from = rows_text(m, "from");
    if text.is_empty() || from.is_empty() {
        return None;
    }
    let mut marker = floor_marker(text);
    if marker == Some("DONE") && m.get("meld_marker").and_then(Value::as_str) != Some("DONE") {
        marker = None;
    }
    Some(Said { from, text: text.to_string(), epoch: epoch_stamp(text), ready: ready_stamp(text), marker })
}

pub fn finished(rows: Vec<Row>) -> bool {
    let room = Room::of(rows);
    let (Some(epoch), Some(convener), seed) = room.seed(None, true) else { return false };
    if convener.is_empty() {
        return false;
    }
    let mut parties: BTreeSet<String> = invited(seed.as_deref().unwrap_or("")).into_iter().collect();
    parties.insert(convener);
    let closed: BTreeSet<String> = room
        .said()
        .filter(|s| s.epoch == Some(epoch) && matches!(s.marker, Some("DONE" | "ABORT")))
        .map(|s| s.from.clone())
        .collect();
    if parties.is_subset(&closed) {
        return true;
    }
    let epoch_rows: Vec<&Said> = room.said().filter(|s| s.epoch == Some(epoch)).collect();
    epoch_rows
        .iter()
        .rposition(|s| meeting::auto_close_why(&s.from, &s.text).is_some())
        .is_some_and(|idx| !epoch_rows[idx + 1..].iter().any(|s| s.marker.is_some() && parties.contains(&s.from)))
}

/// Whether a minted meld room's newest epoch is closed: every party closed its side ([`finished`]), or the meeting [`ended`].
pub(crate) fn is_closed_room(store: &ChatStore, rows: Vec<Row>) -> bool {
    let room = Room::of(rows.clone());
    room.seed(None, true).0.is_some_and(|epoch| ended(store, &room, epoch)) || finished(rows)
}

/// Whether the meeting at `epoch` is over for one of its parties, so its door refuses that party's next row ([`over`]): no
/// answer can come from it, and it waits on nobody. The one check the owed line, the stall wake, the inbox counts and
/// `fleet chat pending` ask. An ABORT ends a meeting, and so does a party's row that hands the floor to a seat outside it.
fn ended(store: &ChatStore, room: &Room, epoch: i64) -> bool {
    let room = room.during(epoch);
    let (_, convener, seed) = room.seed(Some(epoch), true);
    let mut parties = convener.into_iter().chain(invited(seed.as_deref().unwrap_or(""))).filter(|seat| !seat.is_empty());
    parties.any(|seat| over(&Side { store, seat: &seat }.state(&room, epoch, room.rows.len())))
}

pub fn standing_pair(rows: &[Row], carries: Option<&[Value]>, now: &BTreeMap<String, String>) -> Vec<String> {
    let parsed = pair::standing_rows(rows);
    let head = parsed.first().map(|r| standing::tkey(r.id.as_deref(), r.ts.as_deref(), &r.from, &r.text));
    standing::fold(&parsed, carries, head.as_deref(), now).pair
}

struct Room {
    rows: Vec<Row>,
    said: Vec<Option<Said>>,
}

impl Room {
    fn of(rows: Vec<Row>) -> Self {
        let said = rows.iter().map(parse).collect();
        Self { rows, said }
    }

    fn read(store: &ChatStore, room: &str) -> R<Self> {
        let got = read_checked(store, room);
        if got.fault.as_deref() == Some("unreadable") {
            return Err(refused(t("unreadable", &[kv("room", room)])));
        }
        Ok(Self::of(got.rows.clone()))
    }

    fn read_unheld(store: &ChatStore, room: &str) -> R<Self> {
        let got = crate::rows::read_checked_unheld(store, room);
        if got.fault.as_deref() == Some("unreadable") {
            return Err(refused(t("unreadable", &[kv("room", room)])));
        }
        Ok(Self::of(got.rows.clone()))
    }

    fn with(&self, more: impl IntoIterator<Item = Row>) -> Self {
        Self::of(self.rows.iter().cloned().chain(more).collect())
    }

    /// The index range `[start, end)` of `epoch`'s unstamped rows: from its newest problem statement (else first
    /// stamped row) up to the next epoch's problem statement.
    fn epoch_span(&self, epoch: i64) -> (usize, usize) {
        let seeds = self.seeds();
        let stamped = |s: &Option<Said>| s.as_ref().is_some_and(|s| s.epoch == Some(epoch));
        let start = seeds.iter().filter(|s| s.0 == epoch).map(|s| s.3).max().or_else(|| self.said.iter().position(stamped)).unwrap_or(0);
        let end = seeds.iter().filter(|s| s.3 > start && s.0 != epoch).map(|s| s.3).min().unwrap_or(self.said.len());
        (start, end)
    }

    fn row_in_epoch(span: (usize, usize), epoch: i64, idx: usize, s: &Said) -> bool {
        s.epoch.map_or(idx >= span.0 && idx < span.1, |e| e == epoch)
    }

    /// The rows of `epoch`: those stamped with it, and the unstamped ones between its problem statement and the next
    /// epoch's. A plain ABORT ends the meeting it was posted in, never one opened later in the same room.
    fn during(&self, epoch: i64) -> Self {
        let span = self.epoch_span(epoch);
        Self::of(self.rows.iter().zip(&self.said).enumerate().filter(|(i, (_, s))| s.as_ref().is_some_and(|s| Self::row_in_epoch(span, epoch, *i, s))).map(|(_, (row, _))| row.clone()).collect())
    }

    fn said(&self) -> impl Iterator<Item = &Said> {
        self.said.iter().flatten()
    }

    /// `_door_turns`: (sender, epoch) of each turn the door sealed (`meld_marker`).
    fn door_turns(&self) -> Vec<(String, i64)> {
        self.rows
            .iter()
            .zip(&self.said)
            .filter(|(m, _)| crate::render::truthy(m.get("meld_marker")))
            .filter_map(|(_, s)| s.as_ref().and_then(|s| Some((s.from.clone(), s.epoch?))))
            .collect()
    }

    /// `_seeds`: (epoch, convener, text, index) of each problem statement its convener wrote.
    fn seeds(&self) -> Vec<(i64, String, String, usize)> {
        self.said
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let s = s.as_ref()?;
                let e = seed_stamp(&s.text)?;
                let conv = conveners(&s.text);
                (conv.last().is_none_or(|c| *c == s.from)).then(|| (e, s.from.clone(), s.text.clone(), i))
            })
            .collect()
    }

    fn seed_at(&self, epoch: i64) -> (Option<i64>, Option<String>, Option<String>) {
        self.seed(Some(epoch), true)
    }

    /// `_seed`: (epoch, convener, text) of the newest problem statement, or the one at `epoch`; loose, a room with none
    /// answers from its first stamped row.
    fn seed(&self, epoch: Option<i64>, loose: bool) -> (Option<i64>, Option<String>, Option<String>) {
        let found = self.seeds().into_iter().filter(|s| epoch.is_none_or(|e| e == s.0)).max_by_key(|s| (s.0, s.3));
        if let Some((e, c, text, _)) = found {
            return (Some(e), Some(c), Some(text));
        }
        if loose {
            if let Some(s) = self.said().find(|s| s.epoch.is_some() && epoch.is_none_or(|e| Some(e) == s.epoch)) {
                return (s.epoch, Some(s.from.clone()), Some(s.text.clone()));
            }
        }
        (epoch, None, None)
    }

    /// `_reviewers`: the seats the room's invite asked, at `epoch` (else the newest).
    fn reviewers(&self, epoch: Option<i64>) -> Vec<String> {
        invited(self.seed(epoch, false).2.as_deref().unwrap_or(""))
    }

    /// `_seat_epoch`: the newest epoch this seat convened or joined, or one where the door sealed a turn of its.
    fn seat_epoch(&self, seat: &str) -> Option<i64> {
        let convened = self.seeds().into_iter().filter(|s| s.1 == seat).map(|s| s.0);
        let joined = self.said().filter(|s| s.from == seat && s.ready.is_some() && s.epoch == s.ready && s.marker.is_none()).filter_map(|s| s.epoch);
        let turns = self.door_turns().into_iter().filter(|(f, _)| f == seat).map(|(_, e)| e);
        convened.chain(joined).chain(turns).max()
    }

    fn no_epoch(&self, room: &str, epoch: i64, how: &str) -> String {
        let held: BTreeSet<i64> = self.seeds().iter().map(|s| s.0).collect();
        let mut out = t("no_epoch", &[kv("epoch", epoch), kv("room", room)]);
        if held.is_empty() {
            out += &t("holds_none", &[]);
            out += how;
        } else {
            out += &t("holds", &[kv("held", held.iter().map(|e| format!("e:{e}")).collect::<Vec<_>>().join(", "))]);
        }
        out
    }

    /// `_named_seed`: (convener, seed) at `epoch`, or the refusal naming the epochs the room holds.
    fn named_seed(&self, room: &str, epoch: i64, via: &str) -> R<(String, String)> {
        match self.seed(Some(epoch), false) {
            (_, Some(c), Some(s)) => Ok((c, s)),
            _ => Err(refused(format!("fleet chat {via}: {}", self.no_epoch(room, epoch, &t("was_invited", &[kv("room", room)]))))),
        }
    }
}

/// `(parties, required)` for a blind converge round at `epoch`:
/// - `parties`: convener, every invited seat, and every seat whose `READY:<epoch>` row stands in `room`
///   before the round's `REVEAL` (deduped case-insensitively, preserving first-seen order).
/// - `required`: `converge::required_parties(convener, invited)` plus every seat that joined with
///   `READY:<epoch>` before the round's `REVEAL` (deduped case-insensitively).
fn blind_parties_of(room: &Room, epoch: i64, convener: Option<&str>, invited: &[String]) -> (Vec<String>, Vec<String>) {
    let mut parties: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<String>, seat: &str| {
        if !seat.is_empty() && !has(list, seat) {
            list.push(seat.to_string());
        }
    };
    if let Some(c) = convener {
        push_unique(&mut parties, c);
    }
    for p in invited {
        push_unique(&mut parties, p);
    }
    let mut required = converge::required_parties(convener, invited);
    for s in room.said() {
        if s.epoch != Some(epoch) {
            continue;
        }
        if converge::is_reveal(&s.text, epoch) && (has(&parties, &s.from) || s.from == converge::SENDER) {
            break;
        }
        if s.ready == Some(epoch) && s.marker.is_none() {
            push_unique(&mut parties, &s.from);
            push_unique(&mut required, &s.from);
        }
    }
    (parties, required)
}

/// The seats of `epoch` whose latest join/leave event is a `[MELD-LEFT] seat=<name>` row of their own, each with
/// the row's position in `said`: a leave is the seat's own act, so only a row the named seat posted counts — a
/// member cannot post another seat out of the meeting — and a later READY row of the same seat joins it again,
/// last event wins. What the seat said BEFORE the leave is real history; only its rows after it are inert.
fn left_seats(room: &Room, epoch: i64) -> BTreeMap<String, usize> {
    let span = room.epoch_span(epoch);
    let mut left = BTreeMap::new();
    for (i, s) in room.said.iter().enumerate() {
        let Some(s) = s.as_ref().filter(|s| Room::row_in_epoch(span, epoch, i, s)) else { continue };
        if let Some(name) = left_seat(&s.text).filter(|name| name == &s.from) {
            left.insert(name, i);
        } else if s.ready == Some(epoch) && s.epoch == Some(epoch) && s.marker.is_none() {
            left.remove(&s.from);
        }
    }
    left
}

/// Place `seat`'s delivery cursor at `room`'s current end, under the room's cursor lock, so the rows behind it are not
/// owed back to the seat. A room with no log (or no readable size) leaves the cursor untouched: nothing to step out of.
fn place_at_end(store: &crate::store::ChatStore, room: &str, seat: &str, session: Option<&str>) -> Result<(), Refused> {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(store.room_path(room)) else { return Ok(()) };
    let (dev, ino) = (meta.dev(), meta.ino());
    let size = meta.len();
    let _held = crate::cursor::minting(store, room, seat, session).map_err(|e| refused(format!("chat.post: {e}")))?;
    let end = crate::cursor::state(dev, ino, size, None, None, false, size, crate::cursor::Anchor::Unknown);
    crate::cursor::commit(store, room, seat, session, Some(end), None).map_err(|e| refused(format!("chat.post: {e}")))
}

/// `_room_ref`: ROOM or ROOM@EPOCH.
fn room_ref(reference: &str, via: &str) -> R<(String, Option<i64>)> {
    let Some((room, epoch)) = reference.split_once('@') else { return Ok((reference.to_string(), None)) };
    let room = room.trim_start();
    let epoch = epoch.trim_end();
    let ok = !room.is_empty() && !room.contains(py_space) && !epoch.is_empty() && epoch.len() <= 12 && epoch.bytes().all(|b| b.is_ascii_digit());
    if !ok {
        return Err(refuse(via, "room_ref", &[kv("got", crate::render::py_repr(&json!(reference)))]));
    }
    Ok((room.to_string(), epoch.parse().ok()))
}

// ----------------------------------------------------------------------------------------------- one seat's side of it

/// `_state`: this seat's side of a meld, its own rows wherever they are and the others' as far as it has read.
#[derive(Clone, Debug, Default)]
struct St {
    epoch: i64,
    convener: Option<String>,
    seed: String,
    role: &'static str,
    invited: Vec<String>,
    accept: BTreeSet<String>,
    /// seat -> the `said` position of its `[MELD-LEFT]` row: out of the meeting from there on, its earlier rows live.
    left: BTreeMap<String, usize>,
    done: BTreeSet<String>,
    spoke: BTreeSet<String>,
    joined: BTreeSet<String>,
    aborted: bool,
    own_done: bool,
    own_spoke: bool,
    converge: bool,
    coordinate: bool,
    blind: Option<i64>,
    revealed: bool,
    revealed_by: Option<String>,
    outside: Vec<String>,
}

struct Door<'a> {
    store: &'a ChatStore,
    poster: &'a Poster<'a>,
    seat: String,
    via: String,
    client: Value,
    session: Option<String>,
    review: Review<'a>,
}

impl Door<'_> {
    fn side(&self) -> Side<'_> {
        Side { store: self.store, seat: &self.seat }
    }

    fn state(&self, room: &Room, epoch: i64, idx: usize) -> St {
        self.side().state(room, epoch, idx)
    }

    fn step(&self, st: &mut St, got: &Said, pos: usize) -> Option<(&'static str, Option<&'static str>, String)> {
        self.side().step(st, got, pos)
    }

    fn outside_mentions(&self, text: &str, members: &BTreeSet<String>) -> Vec<String> {
        self.side().outside_mentions(text, members)
    }
}

/// One seat's reading of a room, which needs no poster: the door and [`owed_melds`] judge a meeting's end by it alike.
struct Side<'a> {
    store: &'a ChatStore,
    seat: &'a str,
}

impl Side<'_> {
    fn state(&self, room: &Room, epoch: i64, idx: usize) -> St {
        let seat = self.seat;
        let (_, convener, seed) = room.seed(Some(epoch), true);
        let seed = seed.unwrap_or_default();
        let invited = invited(&seed);
        let mut st = St {
            epoch,
            role: if convener.as_deref() == Some(seat) { "convener" } else { "joiner" },
            accept: convener.iter().chain(invited.iter()).filter(|s| *s != seat).cloned().collect(),
            converge: converge::is_converge(&seed),
            coordinate: coordinate::is_coordinate(&seed),
            blind: converge::blind_window(&seed),
            convener,
            invited,
            seed,
            ..St::default()
        };
        let span = room.epoch_span(epoch);
        let mut mine = room.rows.len();
        for (i, got) in room.said.iter().enumerate() {
            let Some(got) = got else { continue };
            if got.from != seat || !Room::row_in_epoch(span, epoch, i, got) {
                continue;
            }
            if got.ready.is_some() && got.marker.is_none() {
                mine = mine.min(i);
            } else if let Some(mk) = got.marker.filter(|_| seed_stamp(&got.text).is_none()) {
                st.own_spoke = true;
                st.own_done |= mk == "DONE";
                st.aborted |= mk == "ABORT";
            }
        }
        for s in room.said[..mine].iter().flatten() {
            if s.from != seat && s.epoch.is_some() && s.ready == Some(epoch) && s.marker.is_none() {
                st.accept.insert(s.from.clone());
            }
        }
        if seed_stamp(&st.seed).is_none() {
            let conv = st.convener.clone().unwrap_or_default();
            st.accept.remove(&conv);
            st.accept.extend(room.door_turns().into_iter().filter(|(_, e)| *e == epoch).map(|(f, _)| f));
            st.accept.remove(seat);
        }
        // A `[MELD-LEFT]` row is the seat's own act: from it on the seat is out of the meeting — out of `accept`
        // and of every member list, and its rows past the leave are inert to `step` (what it said while still
        // in is real history the replay reads).
        st.left = left_seats(room, epoch);
        for left in st.left.keys() {
            st.accept.remove(left);
        }
        for (i, s) in room.said[..idx.min(room.said.len())].iter().enumerate() {
            let Some(s) = s.as_ref().filter(|s| Room::row_in_epoch(span, epoch, i, s)) else { continue };
            self.step(&mut st, s, i);
        }
        // The replay rebuilds a leaver's earlier membership — its READY re-adds it to `accept` while its rows
        // are still live. The member lists read the live set only, so the leave stands at the end as at the start.
        for left in st.left.keys() {
            st.accept.remove(left);
        }
        st
    }

    /// `_step`: one row read by this seat at `said` position `pos` -> what it is to the reader: None, or
    /// (kind, marker, sender).
    fn step(&self, st: &mut St, got: &Said, pos: usize) -> Option<(&'static str, Option<&'static str>, String)> {
        let seat = self.seat;
        if got.from == seat || got.epoch.is_some_and(|e| e != st.epoch) {
            return None;
        }
        // A seat that left the meeting is out of it FROM its leave row on: what it posted while still in is
        // real history the others read and deliver, its READY never re-adds it past the leave.
        if st.left.get(&got.from).is_some_and(|&at| pos > at) {
            return None;
        }
        // The leave row itself is the exit: a READY earlier in this same pass put the seat back in `accept`;
        // the leave takes it out again, so every read after it in the pass sees the seat as gone. The row
        // itself stays inert like the ones past it — members learn of the leave from the member lists.
        if st.left.get(&got.from).is_some_and(|&at| pos == at) {
            st.accept.remove(&got.from);
            return None;
        }
        let (frm, text, marker) = (got.from.clone(), got.text.as_str(), got.marker);
        // Membership is judged AT THE ROW'S POSITION: a seat that has since left was still in
        // when this row was written, so its pre-leave rows are member rows — never outsiders,
        // and party rows for the blind gates — no matter what the live member list says now.
        let member_then = st.accept.contains(&frm) || st.left.get(&frm).is_some_and(|&at| pos < at);
        let party = member_then || st.convener.as_deref() == Some(frm.as_str());
        if st.blind.is_some() && converge::is_reveal(text, st.epoch) && (party || frm == converge::SENDER) {
            if st.revealed && !(st.revealed_by.as_deref() == Some(converge::SENDER) && frm != converge::SENDER) {
                return None;
            }
            st.revealed = true;
            st.revealed_by = Some(frm.clone());
            return Some(("reveal", marker, frm));
        }
        if st.blind.is_some() && marker == Some("HOLD") && converge::is_sealed(text, st.epoch) && party {
            st.spoke.insert(frm.clone());
            return Some(("sealed", marker, frm));
        }
        if got.ready.is_some() && marker.is_none() && got.ready == Some(st.epoch) {
            st.accept.insert(frm.clone());
            let first = st.joined.is_empty() && st.spoke.is_empty() && !st.own_spoke && st.role == "convener";
            st.joined.insert(frm.clone());
            return first.then_some(("ready", None, frm));
        }
        if !st.accept.is_empty() && !member_then {
            return (got.ready.is_some() || marker.is_some()).then_some(("outsider", None, frm));
        }
        let marker = marker?;
        if st.own_done && matches!(marker, "YIELD" | "HOLD") {
            return Some(("late", Some(marker), frm));
        }
        // A seat that left was a member while the rows around its leave were written: its @-name in an
        // earlier YIELD/HOLD is no outsider mention. It stays out of `accept` and every member list —
        // this set is read only by `outside_mentions`.
        let members: BTreeSet<String> = st.accept.iter().cloned().chain(st.left.keys().cloned()).chain([seat.to_string()]).collect();
        let outside = if matches!(marker, "YIELD" | "HOLD") { self.outside_mentions(text, &members) } else { Vec::new() };
        st.spoke.insert(frm.clone());
        st.outside = outside;
        let named = st.convener.as_deref() == Some(frm.as_str()) || st.invited.contains(&frm);
        if marker == "ABORT" && seed_stamp(&st.seed).is_some() && !named {
            st.done.insert(frm.clone());
            return Some(("departed", Some(marker), frm));
        }
        st.aborted |= marker == "ABORT";
        if marker == "DONE" {
            st.done.insert(frm.clone());
        }
        Some((match marker { "ABORT" => "abort", "DONE" => "done", _ => "floor" }, Some(marker), frm))
    }

    /// `_outside_mentions`: direct @addresses outside this meld's members. Only a token that can wake a seat is one, and an
    /// unreadable roster proves no token is prose.
    fn outside_mentions(&self, text: &str, members: &BTreeSet<String>) -> Vec<String> {
        let known: BTreeSet<String> = members.iter().filter(|m| !m.is_empty()).map(|m| cf(m)).collect();
        let tokens: Vec<(String, String)> = at_tokens(&crate::address::strip_code_spans(text))
            .into_iter()
            .map(|token| (cf(&token), token))
            .filter(|(low, token)| !known.contains(low) && !crate::address::broadcast_token(&format!("@{token}")))
            .collect();
        // The roster is read only for a row that names somebody else: most rows of a long meeting name its own members.
        if tokens.is_empty() {
            return Vec::new();
        }
        let (rows, failed) = crate::roster::roster_checked_shared(self.store);
        let keys: BTreeSet<String> = rows.keys().map(|k| cf(k)).collect();
        let now = now_s();
        let aliases: BTreeMap<String, String> = rows
            .iter()
            .flat_map(|(key, row)| crate::roster::rename_aliases(row.as_object(), now).into_iter().map(move |(old, _)| (cf(&old), cf(key))))
            .collect();
        let mut out: Vec<(String, String)> = Vec::new();
        for (low, token) in tokens {
            let seat = if keys.contains(&low) { Some(low.clone()) } else { aliases.get(&low).cloned() };
            if (failed || seat.is_some_and(|s| !known.contains(&s))) && !out.iter().any(|(l, _)| *l == low) {
                out.push((low, token));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.into_iter().map(|(_, t)| t).collect()
    }
}

/// `_status`: where this seat's side stands.
fn status(st: &St) -> &'static str {
    // A seat that left after DONE-ing still counts as done: its DONE was real history written while it was
    // in, so the meeting can still reach peer-done/done-mutual without it ever answering again.
    let left_done = st.left.keys().any(|s| st.done.contains(s));
    let all_done = st.accept.is_subset(&st.done) && (!st.accept.is_empty() || left_done);
    if st.aborted || st.own_done {
        return if st.aborted { "aborted" } else if all_done { "done-mutual" } else { "done" };
    }
    if all_done {
        return "peer-done";
    }
    if st.role == "convener" && st.joined.is_empty() && st.spoke.is_empty() && !st.own_spoke {
        "invited"
    } else {
        "active"
    }
}

/// Whether this seat's side is over: `say` refuses every row into it (`say_aborted`, `say_done-mutual`).
fn over(st: &St) -> bool {
    matches!(status(st), "aborted" | "done-mutual")
}

// ----------------------------------------------------------------------------------------------------- read positions

fn read_json_checked(path: &std::path::Path) -> std::io::Result<Option<Map<String, Value>>> {
    let bytes = match fleetd_infra::filecache::read_bounded(path, 1 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => Ok(Some(m)),
        Ok(_) | Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid json object",
        )),
    }
}

fn read_json(path: &std::path::Path) -> Option<Map<String, Value>> {
    read_json_checked(path).ok().flatten()
}

fn read_json_room(path: &std::path::Path) -> std::io::Result<Option<String>> {
    read_json_checked(path).map(|got| got.and_then(|m| m.get("room")?.as_str().map(str::to_string)))
}

type TipLines = (BTreeSet<String>, BTreeSet<String>);

const MELD_ROOM_CACHE_MAX: usize = 128;
const MELD_ROOM_CACHE_MAX_BYTES: usize = 16 << 20;
const MELD_EXTRA_EPOCHS_MAX: usize = 16;
const MELD_EXTRA_EPOCHS_MAX_BYTES: usize = 1 << 20;

#[derive(Default)]
struct ExtraEpochCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<i64, (Arc<Room>, usize, u64)>,
}

/// Compact per-room active-epoch snapshot for `owed_melds` and `meeting_ended`: keeps only
/// the epochs referenced by any seat's latest epoch or the newest seed (typically 1-2 epochs),
/// plus the set of all epochs present in the room (0-read rejection of absent epochs) and a small
/// bounded LRU of on-demand historical epochs (`extra_epochs`) so historical invite checks do not
/// re-read multi-MB standing meld transcripts on every `PostToolUse`.
struct CachedMeldRoom {
    seat_epochs: HashMap<String, i64>,
    newest_seed: (Option<i64>, Option<String>, Option<String>),
    epochs: HashMap<i64, Arc<Room>>,
    present_epochs: BTreeSet<i64>,
    extra_epochs: Mutex<ExtraEpochCache>,
    extra_bytes: AtomicUsize,
    approx_bytes: usize,
}

impl CachedMeldRoom {
    fn get_extra_epoch(&self, epoch: i64) -> Option<Arc<Room>> {
        let mut cache = self.extra_epochs.lock().unwrap_or_else(|e| e.into_inner());
        let next_tick = cache.tick.wrapping_add(1);
        let entry = cache.entries.get_mut(&epoch)?;
        entry.2 = next_tick;
        let hit = Arc::clone(&entry.0);
        cache.tick = next_tick;
        Some(hit)
    }

    fn insert_extra_epoch(&self, rooms: &Mutex<MeldRoomCache>, epoch: i64, sub: Arc<Room>) {
        let bytes = room_approx_bytes(&sub);
        if bytes > MELD_EXTRA_EPOCHS_MAX_BYTES {
            return;
        }
        let mut cache = self.extra_epochs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, old_bytes, _)) = cache.entries.remove(&epoch) {
            cache.total_bytes = cache.total_bytes.saturating_sub(old_bytes);
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.total_bytes = cache.total_bytes.saturating_add(bytes);
        cache.entries.insert(epoch, (sub, bytes, tick));
        while cache.entries.len() > MELD_EXTRA_EPOCHS_MAX || cache.total_bytes > MELD_EXTRA_EPOCHS_MAX_BYTES {
            let Some(oldest) = cache.entries.iter().min_by_key(|(_, (_, _, t))| *t).map(|(k, _)| *k) else {
                break;
            };
            if let Some((_, gone_bytes, _)) = cache.entries.remove(&oldest) {
                cache.total_bytes = cache.total_bytes.saturating_sub(gone_bytes);
            }
        }
        self.extra_bytes.store(cache.total_bytes, Ordering::Relaxed);
        drop(cache);
        // History grows after the room lookup; the next read may never come.
        rooms.lock().unwrap_or_else(|e| e.into_inner()).trim();
    }

    fn extra_bytes(&self) -> usize {
        self.extra_bytes.load(Ordering::Relaxed)
    }
}

fn room_approx_bytes(sub: &Room) -> usize {
    let row_bytes: usize = sub
        .rows
        .capacity()
        .saturating_mul(std::mem::size_of::<Row>())
        .saturating_add(
            sub.rows
                .iter()
                .map(|r| fleetd_infra::heap::json_object_bytes_unsampled(r) as usize)
                .sum::<usize>(),
        );
    let said_bytes: usize = sub
        .said
        .capacity()
        .saturating_mul(std::mem::size_of::<Option<Said>>())
        .saturating_add(
            sub.said
                .iter()
                .flatten()
                .map(|s| s.from.capacity().saturating_add(s.text.capacity()))
                .sum::<usize>(),
        );
    std::mem::size_of::<Room>()
        .saturating_add(row_bytes)
        .saturating_add(said_bytes)
}

struct MeldRoomEntry {
    stamp: FileStamp,
    room: Arc<CachedMeldRoom>,
    entry_bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct MeldRoomCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, MeldRoomEntry>,
}

impl MeldRoomCache {
    /// Bytes the cache holds: each room's entry plus the extra historical epochs it keeps (which the census counts).
    fn charge(&self) -> usize {
        self.total_bytes.saturating_add(self.entries.values().map(|e| e.room.extra_bytes()).sum::<usize>())
    }

    /// Drop the least recently read rooms until the cache is within both bounds, extras included.
    fn trim(&mut self) {
        while self.entries.len() > MELD_ROOM_CACHE_MAX || self.charge() > MELD_ROOM_CACHE_MAX_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some(gone) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(gone.entry_bytes);
            }
        }
    }
}

static MELD_ROOM_CACHE: OnceLock<Mutex<MeldRoomCache>> = OnceLock::new();

fn meld_room_cache() -> &'static Mutex<MeldRoomCache> {
    MELD_ROOM_CACHE.get_or_init(Default::default)
}

fn build_cached_meld_room(room: &Room) -> CachedMeldRoom {
    let mut seat_epochs: HashMap<String, i64> = HashMap::new();
    let mut present_epochs: BTreeSet<i64> = BTreeSet::new();
    let mut record = |seat: &str, ep: i64| {
        seat_epochs
            .entry(seat.to_owned())
            .and_modify(|cur| {
                if ep > *cur {
                    *cur = ep;
                }
            })
            .or_insert(ep);
    };
    for (ep, convener, _, _) in room.seeds() {
        present_epochs.insert(ep);
        record(&convener, ep);
    }
    for s in room.said() {
        if let Some(ep) = s.epoch {
            present_epochs.insert(ep);
            if s.ready.is_some() && s.epoch == s.ready && s.marker.is_none() {
                record(&s.from, ep);
            }
        }
    }
    for (from, ep) in room.door_turns() {
        present_epochs.insert(ep);
        record(&from, ep);
    }
    let newest_seed = room.seed(None, false);
    let mut keep_epochs: BTreeSet<i64> = seat_epochs.values().copied().collect();
    if let Some(ep) = newest_seed.0 {
        keep_epochs.insert(ep);
    }
    let mut epochs: HashMap<i64, Arc<Room>> = HashMap::with_capacity(keep_epochs.len());
    let mut approx_bytes = std::mem::size_of::<CachedMeldRoom>()
        .saturating_add(
            seat_epochs
                .capacity()
                .saturating_mul(std::mem::size_of::<(String, i64)>() + 8),
        )
        .saturating_add(seat_epochs.keys().map(String::capacity).sum::<usize>())
        .saturating_add(newest_seed.1.as_ref().map_or(0, String::capacity))
        .saturating_add(newest_seed.2.as_ref().map_or(0, String::capacity))
        .saturating_add(
            epochs
                .capacity()
                .saturating_mul(std::mem::size_of::<(i64, Arc<Room>)>() + 8),
        )
        .saturating_add(present_epochs.len().saturating_mul(std::mem::size_of::<i64>() * 2));
    for ep in keep_epochs {
        let sub = room.during(ep);
        approx_bytes = approx_bytes.saturating_add(room_approx_bytes(&sub));
        epochs.insert(ep, Arc::new(sub));
    }
    CachedMeldRoom {
        seat_epochs,
        newest_seed,
        epochs,
        present_epochs,
        extra_epochs: Mutex::new(ExtraEpochCache::default()),
        extra_bytes: AtomicUsize::new(0),
        approx_bytes,
    }
}

fn load_cached_meld_room(store: &ChatStore, room_name: &str) -> Option<Arc<CachedMeldRoom>> {
    let path = store.room_path(room_name);
    let stamp = FileStamp::of_file(&path).filter(FileStamp::settled);
    if let Some(stamp) = stamp {
        let mut held = meld_room_cache().lock().unwrap_or_else(|e| e.into_inner());
        let next_tick = held.tick.wrapping_add(1);
        if let Some(entry) = held.entries.get_mut(&path) {
            if entry.stamp == stamp {
                entry.tick = next_tick;
                let hit = Arc::clone(&entry.room);
                held.tick = next_tick;
                return Some(hit);
            }
        }
    }
    let room = Room::read_unheld(store, room_name).ok()?;
    let cached = Arc::new(build_cached_meld_room(&room));
    let entry_bytes = cached
        .approx_bytes
        .saturating_add(path.as_os_str().len())
        .saturating_add(std::mem::size_of::<MeldRoomEntry>());
    let settled_post = stamp
        .filter(|_| entry_bytes <= MELD_ROOM_CACHE_MAX_BYTES)
        .filter(|&pre| FileStamp::of_file(&path).filter(FileStamp::settled) == Some(pre));
    let mut held = meld_room_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = held.entries.remove(&path) {
        held.total_bytes = held.total_bytes.saturating_sub(old.entry_bytes);
    }
    if let Some(stamp) = settled_post {
        held.tick = held.tick.wrapping_add(1);
        let tick = held.tick;
        held.total_bytes = held.total_bytes.saturating_add(entry_bytes);
        held.entries.insert(
            path,
            MeldRoomEntry { stamp, room: Arc::clone(&cached), entry_bytes, tick },
        );
        held.trim();
    }
    Some(cached)
}

/// Each (checkout, tip)'s diff lines, cleared whole past 64 tips.
static TIP_LINES: OnceLock<std::sync::Mutex<BTreeMap<(String, String), TipLines>>> = OnceLock::new();

/// `_tip_lines`: (the change's hunk lines, the paths it names) or None when this checkout can't read `tip`, held per (checkout,
/// tip) because a commit's diff never changes, so the say path starts no process for a tip it has read.
fn tip_lines(root: &str, tip: &str) -> Option<TipLines> {
    let held = TIP_LINES.get_or_init(Default::default);
    let key = (root.to_string(), tip.to_string());
    if let Some(got) = held.lock().ok().and_then(|h| h.get(&key).cloned()) {
        return Some(got);
    }
    let (rc, diff) = crate::gitread::git(root, &["diff", "--no-color", "--no-ext-diff", &format!("{tip}^!")]);
    if rc != Some(0) || diff.is_empty() {
        return None;
    }
    let got = meeting::hunk_lines(&String::from_utf8_lossy(&diff));
    if let Ok(mut h) = held.lock() {
        if h.len() >= 64 {
            h.clear();
        }
        h.insert(key, got.clone());
    }
    Some(got)
}

fn read_json_value(path: &std::path::Path) -> Option<Value> {
    let bytes = fleetd_infra::fs::read_regular(path).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()
}

fn int_of(v: Option<&Value>) -> Option<i64> {
    v.filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64)
}

/// `_resolve`: `idx` as it stands in `rows`, found again by the id of the row before it after a rotation; 0 when gone.
fn resolve(rows: &[Row], idx: i64, last: Option<&Value>) -> usize {
    let id_at = |i: usize| rows.get(i).and_then(|r| r.get("id"));
    let Some(last) = last.filter(|v| !v.is_null()) else { return idx.max(0) as usize };
    if idx > 0 && (idx as usize) <= rows.len() && id_at(idx as usize - 1) == Some(last) {
        return idx as usize;
    }
    (0..rows.len()).rev().find(|&i| id_at(i) == Some(last)).map_or(0, |i| i + 1)
}

impl Door<'_> {
    fn cursor_index(&self, room: &str, rows: &[Row]) -> usize {
        let Some(session) = self.session.as_deref() else { return rows.len() };
        let mut name = format!("{}.cursor.{}", slug(room), seat_key(&self.seat));
        if !session.is_empty() {
            name.push('.');
            name.extend(slug(session).chars().take(8));
        }
        let cur_path = self.store.state_path("cursor", &name);
        let cur = match read_json_checked(&cur_path) {
            Ok(None) => return rows.len(),
            Ok(Some(c)) if int_of(c.get("off")).is_some() => c,
            Ok(Some(_)) | Err(_) => return 0,
        };
        let (known, key) = crate::cursor::cursor_row(&Value::Object(cur.clone()));
        let off = cur.get("off").is_some_and(|o| o.as_i64() != Some(0));
        match key {
            Some(key) if known && off => rows.iter().position(|m| m.get("id").and_then(Value::as_str) == Some(key.as_str())).map_or(0, |i| i + 1),
            _ => 0,
        }
    }

    fn path(&self, room: &str, kind: &str) -> std::path::PathBuf { self.path_of(room, kind, &self.seat) }

    fn path_of(&self, room: &str, kind: &str, seat: &str) -> std::path::PathBuf {
        self.store.chat_dir.join(format!("{}.{kind}.{}.json", slug(room), seat_key(seat)))
    }

    /// `_position`: how many of the room's rows this seat has read at this epoch. A say that read rows moves it only once
    /// its own row is in the room.
    fn position(&self, room: &str, rows: &[Row], epoch: i64) -> usize {
        let raw = match read_json_checked(&self.path(room, "meldread")) {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                let old = read_json(&self.path(room, "meld"));
                return old
                    .filter(|o| int_of(o.get("epoch")) == Some(epoch))
                    .and_then(|o| int_of(o.get("idx")))
                    .filter(|&i| i >= 0 && i as usize <= rows.len())
                    .map_or(0, |i| i as usize);
            }
            Err(_) => return 0,
        };
        let Some(mut idx) = int_of(raw.get("idx")).filter(|_| int_of(raw.get("epoch")) == Some(epoch)) else { return 0 };
        let mut last = raw.get("id").cloned();
        if let Some(pending) = raw.get("pending").and_then(Value::as_object) {
            let row = pending.get("row").filter(|r| crate::render::truthy(Some(r)));
            if let (Some(i), Some(row)) = (int_of(pending.get("idx")), row) {
                if rows.iter().any(|r| r.get("id") == Some(row)) {
                    idx = i;
                    last = pending.get("id").cloned();
                }
            }
        }
        resolve(rows, idx, last.as_ref())
    }

    /// `_carry_end`: what this seat read at `epoch` before receipts; a position written since keeps the floor it found.
    fn carry_end(&self, room: &str, rows: &[Row], epoch: i64) -> usize {
        match read_json_checked(&self.path(room, "meldread")) {
            Ok(Some(raw)) => {
                let floor = (int_of(raw.get("epoch")) == Some(epoch))
                    .then(|| raw.get("floor").and_then(Value::as_object))
                    .flatten();
                match floor {
                    Some(f) => int_of(f.get("idx")).map_or(0, |i| resolve(rows, i, f.get("id"))),
                    None => self.position(room, rows, epoch),
                }
            }
            Ok(None) => self.position(room, rows, epoch),
            Err(_) => 0,
        }
    }

    /// `_save_position`: where this seat has read to; `pending` (the read's end, the row whose commit shows it) moves it
    /// only once that row is in the room.
    fn save_position(&self, room: &str, rows: &[Row], epoch: i64, idx: usize, pending: Option<(usize, &str)>) {
        let id_before = |i: usize| if i > 0 && i <= rows.len() { rows[i - 1].get("id").cloned().unwrap_or(Value::Null) } else { Value::Null };
        let floor = self.carry_end(room, rows, epoch);
        let mut got = json!({"room": room, "self": self.seat, "epoch": epoch, "idx": idx, "id": id_before(idx),
                             "floor": {"idx": floor, "id": id_before(floor)}});
        if let Some((end, row)) = pending {
            got["pending"] = json!({"idx": end, "id": id_before(end), "row": row});
        }
        let _ = crate::store::atomic_write(&self.path(room, "meldread"), got.to_string().as_bytes());
    }

    // ------------------------------------------------------------------------------------------- norms and the meeting

    /// `_team_norms` for a coordinate meld: the meeting style and quote rule still stamp, but the stall/abandon bounds
    /// are the kind's own (30 m / 24 h) and the ` kind=coordinate` mark rides the NORMS stamp.
    fn coordinate_norms(&self) -> meeting::Norms {
        let s = self.poster.settings;
        meeting::Norms {
            style: Some(s.text(meeting::STYLE)),
            stall_m: Some(coordinate::STALL_M),
            abandon_h: Some(coordinate::ABANDON_H),
            quote: Some(meeting::QUOTE_RULE),
            kind: Some(coordinate::KIND.to_string()),
            ..meeting::Norms::default()
        }
    }

    fn seed_norms(&self, seed: &str) -> meeting::Norms {
        seed_norms(seed, self.poster.settings)
    }

    fn review_tip(&self, st: &St) -> Option<String> {
        (!st.seed.is_empty()).then(|| self.seed_norms(&st.seed).tip).flatten()
    }

    /// The tip a next line names to close or land on, and what it is (`about`, said in the line): the tip of the newest
    /// AGREED close at this epoch, read as the countersign reads it (`closes`), never the invite's --tip once one exists.
    /// With no AGREED the invite tip is named as only that, and `agreed` is false: it is no land target. A meld invited on
    /// X and AGREED on Y names Y and says X was the invite; AGREED closes on different tips are said too.
    fn next_tip(&self, room: &Room, st: &St) -> NextTip {
        let invite = self.review_tip(st);
        let agreed: Vec<(usize, String, String)> = closes(room, Some(st.epoch))
            .into_values()
            .filter_map(|(i, from, b)| {
                let b = b.filter(|b| b.get("outcome").map(String::as_str) == Some("AGREED"))?;
                Some((i, from, meldblock::code_tip(b.get("tip").map(String::as_str))?))
            })
            .collect();
        let Some((_, _, newest)) = agreed.iter().max_by_key(|a| a.0) else {
            // The line reads as it always has (the invite tip, no label): what changes is that no land line offers it.
            return NextTip { tip: invite, agreed: false, about: String::new() };
        };
        let mut why = Vec::new();
        if let Some(x) = invite.as_deref().filter(|x| *x != newest) {
            why.push(t("next_tip_moved", &[kv("invite", short(x))]));
        }
        if agreed.iter().any(|a| a.2 != *newest) {
            let seats: Vec<String> = agreed.iter().map(|(_, s, tip)| format!("{} on {}", safe(s), short(tip))).collect();
            why.push(t("next_tip_split", &[kv("seats", seats.join(", "))]));
        }
        let about = if why.is_empty() { String::new() } else { format!(" ({})", why.join("; ")) };
        NextTip { tip: Some(newest.clone()), agreed: true, about }
    }

    /// The agreement record for `room` (`agreementops.room_record`), None when it can't be read.
    fn record(&self, room: &str) -> Option<RoomRecord> {
        let ctx = agreement::TargetContext {
            domain_id: "local",
            project_id: self.poster.me.project_id.as_deref(),
            repo_id: None,
        };
        agreement::room_record_with(self.store, &self.store.global_dir, &ctx, room).ok()
    }

    /// `life_of`: the meeting's state at this epoch, read from every row of it.
    fn life(&self, room_name: &str, room: &Room, st: &St) -> meeting::Life {
        let spoken: Vec<meeting::Spoken> = room
            .rows
            .iter()
            .zip(&room.said)
            .filter_map(|(m, s)| {
                let s = s.as_ref().filter(|s| s.epoch == Some(st.epoch))?;
                let at = meeting::row_time(m.get("ts").and_then(Value::as_str));
                Some(meeting::Spoken { from: s.from.clone(), text: s.text.clone(), at, marker: s.marker.map(str::to_string), ready: s.ready.map(i128::from) })
            })
            .collect();
        let convener = st.convener.clone().unwrap_or_else(|| self.seat.clone());
        let n = self.seed_norms(&st.seed);
        let parties: Vec<String> = std::iter::once(convener).chain(st.invited.iter().cloned()).filter(|p| !st.left.contains_key(p)).collect();
        meeting::lifecycle(&spoken, &parties, now_s(), &n, self.record(room_name).as_ref())
    }

    /// `_floor_now`: whose floor it is at this seat's epoch, from the last marker it sent (anywhere) or read (before `idx`).
    fn floor_now(&self, room: &Room, st: &St, idx: usize) -> &'static str {
        let span = room.epoch_span(st.epoch);
        let mut floor = if st.role == "convener" { "you" } else { "them" };
        for (i, s) in room.said.iter().enumerate() {
            let Some(s) = s else { continue };
            if !Room::row_in_epoch(span, st.epoch, i, s) || seed_stamp(&s.text).is_some() {
                continue;
            }
            match s.marker {
                Some(mk @ ("YIELD" | "HOLD")) if s.from == self.seat => floor = if mk == "YIELD" { "them" } else { "you" },
                // A seat that left was still in when its earlier YIELD/HOLD was written: the floor
                // that row passed is real history, so the leave's position — not the live member
                // list — decides whether the row counts.
                Some(mk @ ("YIELD" | "HOLD")) if i < idx && (st.accept.contains(&s.from) || st.left.get(&s.from).is_some_and(|&at| i < at)) => floor = if mk == "YIELD" { "you" } else { "them" },
                _ => {}
            }
        }
        floor
    }

    /// `next_key`: the meld.json `next_step` row for the state this seat's side is in.
    fn next_key(&self, room_name: &str, room: &Room, st: &St, idx: usize) -> String {
        let (status, tip) = (status(st), self.review_tip(st));
        let life = self.life(room_name, room, st);
        if status == "aborted" {
            return "aborted".into();
        }
        if status == "done-mutual" && tip.is_some() && life.state != "agreed" {
            let got = self.record(room_name);
            return if got.is_some_and(|r| !r.heard.contains(&self.seat)) { "sealing" } else { "abandoned" }.into();
        }
        if status == "done-mutual" {
            return if tip.is_none() { "sealed" } else { "sealed_review" }.into();
        }
        if life.state == "closed" {
            return "sealed".into();
        }
        if matches!(life.state.as_str(), "abandoned" | "stalled") {
            return life.state;
        }
        if st.coordinate && status == "done" {
            return "coordinate_wait".into();
        }
        if st.blind.is_some() && matches!(status, "invited" | "active") {
            let (parties, _) = self.blind_parties(room, st);
            let (sealed, revealed) = converge::state(&self.converge_rows(room), st.epoch, &parties);
            if !revealed {
                return if has(&sealed, &self.seat) { "converge_sealed" } else { "converge_blind" }.into();
            }
        }
        let key = match status {
            "done" => "countersign",
            "peer-done" => "close",
            "invited" => "wait_join",
            _ if self.floor_now(room, st, idx) == "you" => "your_floor",
            _ => "their_floor",
        };
        if tip.is_some() && matches!(key, "wait_join" | "your_floor" | "close") { format!("{key}_review") } else { key.into() }
    }

    fn converge_rows(&self, room: &Room) -> Vec<converge::ConvergeRow> {
        room.rows
            .iter()
            .map(|m| converge::ConvergeRow {
                foreign: m.get("foreign").is_some_and(|f| !f.is_null()),
                from: rows_text(m, "from"),
                text: rows_text(m, "text"),
                meld_marker: m.get("meld_marker").and_then(Value::as_str).map(str::to_string),
            })
            .collect()
    }

    fn blind_parties(&self, room: &Room, st: &St) -> (Vec<String>, Vec<String>) {
        let (parties, required) = blind_parties_of(room, st.epoch, st.convener.as_deref(), &st.invited);
        let live = |v: Vec<String>| v.into_iter().filter(|p| !st.left.contains_key(p)).collect();
        (live(parties), live(required))
    }

    /// `_next`: the one `next:` line every recv, say, agree, invite and join ends with.
    fn next(&self, room_name: &str, room: &Room, st: &St, idx: usize, key: Option<&str>) -> String {
        let key = key.map_or_else(|| self.next_key(room_name, room, st, idx), str::to_string);
        let NextTip { tip, agreed, about } = self.next_tip(room, st);
        // A land line names an AGREED tip or none: the invite tip alone is no land target.
        // The tip agreed here may have landed since, or be one no trunk here can answer for: the land line is only for a tip
        // known not to have.
        let (mut trunk, mut why) = (String::new(), String::new());
        let key = match (key.as_str(), tip.as_deref().filter(|_| agreed)) {
            ("sealed_review", None) => "unagreed_review".into(),
            ("sealed_review", Some(tip)) => match landing::of_tip(&self.store.global_dir, self.poster.settings, tip) {
                Landing::Landed(by) => { trunk = by; "landed_review".into() }
                Landing::Unlanded => key,
                Landing::Unknown(reason) => { why = reason; "unknown_review".into() }
            },
            _ => key,
        };
        let open: BTreeSet<String> = st.accept.difference(&st.done).cloned().collect();
        let invited: Vec<String> = st.invited.iter().filter(|i| !st.left.contains_key(*i)).cloned().collect();
        let who = if !open.is_empty() { sorted(&open) } else if !st.accept.is_empty() { sorted(&st.accept) } else { invited.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect() };
        let agree = tip.as_deref().map(|tip| meldblock::agree_command(room_name, tip, st.role == "convener", &invited)).unwrap_or_default();
        let who = names(&who, ", ");
        t_next(&key, &[kv("via", &self.via), kv("room", room_name), kv("who", if who.is_empty() { "the peer".into() } else { who }),
                       kv("tip", tip.as_deref().unwrap_or("SHA")), kv("agree", agree), kv("about", about), kv("trunk", safe(&trunk)), kv("why", safe(&why))])
    }

    /// `_members`: who is in this seat's epoch — never one that left it.
    fn members(&self, room: &Room, st: &St) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = st
            .accept
            .iter()
            .cloned()
            .chain(st.convener.clone().filter(|c| !st.left.contains_key(c)))
            .chain([self.seat.clone()].into_iter().filter(|s| !st.left.contains_key(s)))
            .collect();
        out.extend(
            room.said()
                .filter(|s| s.ready == Some(st.epoch) && s.epoch == Some(st.epoch) && s.marker.is_none() && !st.left.contains_key(&s.from))
                .map(|s| s.from.clone()),
        );
        out
    }

    /// `_turns`: each member's newest turn at this epoch.
    fn turns(&self, room: &Room, st: &St) -> BTreeMap<String, (String, String)> {
        let members = self.members(room, st);
        let mut out: BTreeMap<String, (String, String)> = BTreeMap::new();
        for s in room.said() {
            let kind = if seed_stamp(&s.text).is_some() {
                Some("PROBLEM".to_string())
            } else if let Some(mk) = s.marker {
                Some(mk.to_string())
            } else if s.ready.is_some() && !out.contains_key(&s.from) {
                Some("READY".to_string())
            } else {
                None
            };
            if let Some(kind) = kind.filter(|_| members.contains(&s.from) && s.epoch == Some(st.epoch)) {
                out.insert(s.from.clone(), (kind, s.text.clone()));
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------------- what a read shows

/// `_READY_ROW` fullmatch: `@[\w.-]+ \[MELD e:(\d+)\] READY:\1 \([\w.-]+ joined [^\s()]+\)`.
fn ready_row_epoch(text: &str) -> Option<i64> {
    let rest = text.strip_prefix('@')?;
    let end = name_run(rest, 0, "");
    let rest = rest[end..].strip_prefix(" [MELD e:").filter(|_| end > 0)?;
    let (e, at) = digits_at(rest, 0)?;
    let rest = rest[at..].strip_prefix("] READY:")?;
    let (r, at) = digits_at(rest, 0)?;
    let rest = rest[at..].strip_prefix(" (")?;
    let end = name_run(rest, 0, "");
    let tail = rest[end..].strip_prefix(" joined ").filter(|_| end > 0)?.strip_suffix(')')?;
    (e == r && !tail.is_empty() && !tail.contains(|c: char| py_space(c) || c == '(' || c == ')')).then_some(e)
}

/// `_INVITE_ROW` match: `(?:@?[\w.-]+ )+\[MELD-INVITE e:(\d+)\] room=(\S+) JOIN: fleet chat [\w-]+ join \2@\1 THEN: ...`.
fn invite_row_epoch(text: &str) -> Option<i64> {
    let at = text.find(" [MELD-INVITE e:")?;
    let lead = &text[..at];
    if lead.is_empty() || !lead.split(' ').all(|w| { let w = w.strip_prefix('@').unwrap_or(w); !w.is_empty() && name_run(w, 0, "") == w.len() }) {
        return None;
    }
    let rest = &text[at + 16..];
    let (e, end) = digits_at(rest, 0)?;
    let rest = rest[end..].strip_prefix("] room=")?;
    let room_end = rest.find(py_space)?;
    let room = &rest[..room_end];
    let rest = rest[room_end..].strip_prefix(" JOIN: fleet chat ")?;
    let via_end = name_run(rest, 0, "") ;
    let rest = rest[via_end..].strip_prefix(" join ")?.strip_prefix(&format!("{room}@{e} THEN: fleet chat "))?;
    let via_end = name_run(rest, 0, "");
    rest[via_end..].strip_prefix(&format!(" recv {room} || topic: "))?;
    Some(e)
}

/// `_protocol`: a row of this epoch's own protocol from another seat that the door reads silently: its invite, or a READY.
fn protocol(s: &Said, seat: &str, epoch: i64) -> bool {
    if s.from == seat || s.epoch != Some(epoch) || s.marker.is_some() {
        return false;
    }
    let door = if s.ready == Some(epoch) { ready_row_epoch(&s.text) } else { invite_row_epoch(&s.text) };
    door == Some(epoch)
}

/// What `Door::next_tip` reads: the tip a next line names, whether a close AGREED it, and the words that say what it is.
struct NextTip {
    tip: Option<String>,
    agreed: bool,
    about: String,
}

/// Each seat's newest [DONE] at `epoch` (any epoch with None), keyed by its casefolded name: (its row, the seat, its outcome
/// block). A later close with no block, or another outcome, withdraws the seat's earlier AGREED, as the countersign reads it.
fn closes(room: &Room, epoch: Option<i64>) -> BTreeMap<String, (usize, String, Option<meldblock::Outcome>)> {
    let mut last = BTreeMap::new();
    for (i, s) in room.said.iter().enumerate() {
        let Some(s) = s.as_ref().filter(|s| s.marker == Some("DONE") && epoch.is_none_or(|e| s.epoch == Some(e))) else { continue };
        last.insert(cf(&s.from), (i, s.from.clone(), meldblock::parse_outcome(&s.text).0));
    }
    last
}

/// A tip as a line names it beside another: its first 12 hex.
fn short(tip: &str) -> &str {
    tip.get(..12).unwrap_or(tip)
}

struct Chunk {
    rc: Option<i64>,
    lines: Vec<String>,
    next: usize,
    ignored: Vec<String>,
    late: usize,
    seen: Vec<(usize, Option<String>)>,
}

impl Door<'_> {
    fn ignored(&self, ignored: &[String], accept: &BTreeSet<String>) -> Vec<String> {
        if ignored.is_empty() {
            return Vec::new();
        }
        vec![t("ignored", &[kv("n", ignored.len()), kv("who", pinned(ignored)), kv("pinned", pinned(accept))])]
    }

    fn floor_line(&self, marker: &str, frm: &str, st: &St, room: &str) -> String {
        let c = [kv("via", &self.via), kv("room", room), kv("who", safe(frm)), kv("n", st.accept.len() + 1)];
        if st.accept.len() <= 1 {
            return t(if marker == "YIELD" { "floor_yours" } else { "floor_peers" }, &c);
        }
        if marker != "YIELD" {
            return t("floor_held", &c);
        }
        let pending: Vec<String> = st.accept.iter().filter(|x| *x != frm && !st.done.contains(*x) && !st.spoke.contains(*x)).cloned().collect();
        let pending = if pending.is_empty() { "no one else".to_string() } else { names(&pending, ", ") };
        t("floor_open", &[c[0].clone(), c[1].clone(), c[2].clone(), c[3].clone(), kv("pending", pending)])
    }

    fn done_tail(&self, kind: &str, frm: &str, st: &St, room_name: &str, room: &Room, closing: bool) -> String {
        let c = |extra: Vec<(&'static str, String)>| {
            let mut v = vec![kv("via", &self.via), kv("room", room_name), kv("who", safe(frm)), kv("done", st.done.len()), kv("of", st.accept.len())];
            v.extend(extra);
            v
        };
        if st.accept.iter().any(|p| !st.done.contains(p)) {
            if kind == "departed" {
                return t("departed_open", &c(vec![]));
            }
            let rest = if st.coordinate { "coordinate_rest" } else if closing { "countersigns" } else { "standup_goes_on" };
            return t("closed_open", &c(vec![kv("rest", t(rest, &[]))]));
        }
        let tail = if closing {
            t("sealed", &c(vec![kv("outcome", self.sealed_outcome(room_name, room, st))]))
        } else {
            t(if st.accept.len() == 1 { "peer_left" } else { "all_closed" }, &c(vec![]))
        };
        if kind == "departed" { t("departed", &c(vec![kv("tail", tail)])) } else { tail }
    }

    /// `_sealed_outcome`: what a sealed meld agreed, in the words `status` uses.
    fn sealed_outcome(&self, room_name: &str, room: &Room, st: &St) -> String {
        if st.coordinate {
            return t("sealed_coordinate", &[]);
        }
        let life = self.life(room_name, room, st);
        if life.state == "agreed" {
            return t("sealed_agreed", &[]);
        }
        t("sealed_unagreed", &[kv("why", if life.why.is_empty() { "no agreement".into() } else { life.why }), kv("via", "meld")])
    }

    /// `_chunk`: the next chunk from a member at or after `start`; rc None when there is none.
    fn chunk(&self, room_name: &str, room: &Room, st: &mut St, start: usize) -> Chunk {
        let span = room.epoch_span(st.epoch);
        let mut got = Chunk { rc: None, lines: Vec::new(), next: room.rows.len(), ignored: Vec::new(), late: 0, seen: Vec::new() };
        for i in start..room.rows.len() {
            let closing = st.own_done;
            let Some(said) = room.said[i].as_ref().filter(|s| Room::row_in_epoch(span, st.epoch, i, s)) else { continue };
            let event = self.step(st, said, i);
            let Some((kind, marker, frm)) = event.clone().filter(|e| !matches!(e.0, "outsider" | "late")) else {
                match event {
                    Some(("outsider", _, frm)) => got.ignored.push(frm),
                    Some(("late", ..)) => got.late += 1,
                    None if protocol(said, &self.seat, st.epoch) => got.seen.push((i, None)),
                    _ => {}
                }
                continue;
            };
            let c = [kv("via", &self.via), kv("room", room_name), kv("epoch", st.epoch), kv("who", safe(&frm)), kv("text", &said.text)];
            let tail = self.ignored(&got.ignored, &st.accept);
            let lines: Vec<String> = match kind {
                "abort" => tl("abort", &c),
                "ready" => vec![t("ready_in", &c)],
                "sealed" | "reveal" => vec![t("head", &c), t(&format!("converge_{kind}"), &[])],
                "done" | "departed" => vec![t("head", &c), self.done_tail(kind, &frm, st, room_name, room, closing)],
                _ => {
                    let mut one = vec![t("head", &c)];
                    if !st.outside.is_empty() {
                        one.push(t("names_outside", &[kv("room", room_name), kv("names", at_names(&st.outside)), kv("via", &self.via)]));
                    }
                    one.push(self.floor_line(marker.unwrap_or(""), &frm, st, room_name));
                    one
                }
            };
            got.lines = lines.into_iter().chain(tail).collect();
            got.rc = Some(if kind == "abort" { EXIT_ABORT } else { 0 });
            got.next = i + 1;
            got.seen.push((i, Some(got.lines.join("\n"))));
            return got;
        }
        got
    }

    /// Whether this seat has closed its side of a meeting that still goes on, so a row may open it again.
    fn side_open(&self, room_name: &str, room: &Room, st: &St) -> bool {
        status(st) == "done" && !matches!(self.life(room_name, room, st).state.as_str(), "closed" | "abandoned")
    }

    fn reopened(&self, room_name: &str, room: &Room, st: &St) -> Vec<usize> {
        if self.side_open(room_name, room, st) { self.after_close(room, st) } else { Vec::new() }
    }

    /// A member's YIELD or HOLD posted after the newest marked row of this seat's closed side, oldest first.
    fn after_close(&self, room: &Room, st: &St) -> Vec<usize> {
        if !st.own_done {
            return Vec::new();
        }
        let span = room.epoch_span(st.epoch);
        let here = |i: usize, s: &Said| Room::row_in_epoch(span, st.epoch, i, s) && s.marker.is_some() && seed_stamp(&s.text).is_none();
        let Some(mine) = room.said.iter().enumerate().rposition(|(i, s)| s.as_ref().is_some_and(|s| s.from == self.seat && here(i, s))) else { return Vec::new() };
        // Membership at the row's position again: a seat that has since left was still in when its
        // earlier YIELD/HOLD was written, so that row reopens the side like any member's would.
        let theirs = |i: usize, s: &Said| s.from != self.seat && here(i, s) && matches!(s.marker, Some("YIELD" | "HOLD"))
            && (st.accept.contains(&s.from) || st.convener.as_deref() == Some(s.from.as_str()) || st.left.get(&s.from).is_some_and(|&at| i < at));
        (mine + 1..room.said.len()).filter(|&i| room.said[i].as_ref().is_some_and(|s| theirs(i, s))).collect()
    }

    /// One row as `recv` hands it over: whole, or when too long for a read, its id and first line, which claims nothing.
    fn handed(&self, room_name: &str, room: &Room, st: &St, i: usize) -> (String, Option<(usize, Option<String>)>) {
        let Some(said) = room.said[i].as_ref() else { return (String::new(), None) };
        let c = [kv("room", room_name), kv("epoch", st.epoch), kv("who", safe(&said.from))];
        let line = t("head", &[c.as_slice(), &[kv("text", &said.text)]].concat());
        let (bytes, tall) = crate::render::size(&line);
        if bytes <= crate::render::FULL_BYTES / 2 && tall <= crate::render::FULL_LINES / 2 {
            return (line.clone(), Some((i, Some(line))));
        }
        let first: String = said.text.lines().next().unwrap_or("").chars().take(200).collect();
        (t("row_long", &[c.as_slice(), &[kv("first", first), kv("id", rows_text(&room.rows[i], "id"))]].concat()), None)
    }

    fn nothing_lines(&self, room_name: &str, room: &Room, st: &St, ignored: &[String], late: usize) -> Vec<String> {
        let c = [kv("via", &self.via), kv("room", room_name)];
        let tail = self.ignored(ignored, &st.accept);
        let life = self.life(room_name, room, st);
        let head: Vec<String> = if life.state == "closed" {
            vec![life.why]
        } else if life.state == "abandoned" {
            vec![t("abandoned", &[c[0].clone(), c[1].clone(), kv("why", &life.why)])]
        } else if life.state == "stalled" {
            vec![t("stalled", &[c[0].clone(), c[1].clone(), kv("idle", life.idle_m), kv("why", &life.why)])]
        } else if st.own_done {
            let open: Vec<String> = st.accept.difference(&st.done).cloned().collect();
            let who = if open.is_empty() { "?".into() } else { names(&open, ", ") };
            let mut out = vec![t(if st.coordinate { "closing_coordinate" } else { "closing" }, &[c[0].clone(), c[1].clone(), kv("who", who)])];
            if late > 0 {
                out.push(t("late", &[kv("n", late)]));
            }
            out
        } else {
            let unjoined: Vec<String> = st.accept.iter().filter(|p| !st.joined.contains(*p) && !st.spoke.contains(*p) && !st.done.contains(*p)).cloned().collect();
            if !unjoined.is_empty() && st.spoke.is_empty() && st.done.is_empty() {
                tl("nojoin", &[c[0].clone(), c[1].clone(), kv("who", names(&unjoined, ", "))])
            } else {
                let holders = if is_pair(room_name) { self.holders(room, st) } else { Vec::new() };
                if holders.is_empty() {
                    tl("quiet", &c)
                } else {
                    let mut out = vec![t("held", &c)];
                    for (who, why) in holders {
                        let who = if who == self.seat { "you are".to_string() } else { format!("{} is", safe(&who)) };
                        out.push(t("holding", &[kv("who", who), kv("why", why)]));
                    }
                    out.push(t("held_tail", &c));
                    out
                }
            }
        };
        head.into_iter().chain(tail).collect()
    }

    /// The members whose newest turn is a HOLD saying `HOLDING:` and why (`_HOLDING_RE`), in a pair room.
    fn holders(&self, room: &Room, st: &St) -> Vec<(String, String)> {
        self.turns(room, st)
            .into_iter()
            .filter(|(_, (mark, _))| mark == "HOLD")
            .filter_map(|(who, (_, text))| {
                let body = text.trim_end_matches(py_space);
                let body = MARKERS.iter().find_map(|m| body.strip_suffix(&format!("[{m}]"))).unwrap_or(text.as_str());
                let why = holding_why(body)?;
                Some((who, meldblock::joined(&why).chars().take(160).collect()))
            })
            .collect()
    }
}

/// `_HOLDING_RE.search` group 1: `(?m)\bHOLDING:[ \t]*(.*)$`, non-empty once stripped.
fn holding_why(text: &str) -> Option<String> {
    text.match_indices("HOLDING:").find_map(|(i, _)| {
        if text[..i].chars().next_back().is_some_and(word_char) {
            return None;
        }
        let rest = text[i + 8..].trim_start_matches([' ', '\t']);
        let line = rest.split('\n').next().unwrap_or("");
        Some(line.to_string())
    }).filter(|w| !w.trim().is_empty())
}

/// `_is_pair`: a task's pair room (`<word>-<n>`) or a minted pair room.
pub(crate) fn is_pair(room: &str) -> bool {
    if let Some(rest) = room.strip_prefix("meld-0-pair-") {
        return (1..=48).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    }
    if room.starts_with("meld-") || room.starts_with("dm-") {
        return false;
    }
    let Some((word, n)) = room.rsplit_once('-') else { return false };
    let word_ok = (1..=16).contains(&word.len())
        && word.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !word.starts_with('-')
        && !word.ends_with('-');
    word_ok && (1..=9).contains(&n.len()) && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
}

/// `_MINTED`: `meld-\d+-[a-z0-9-]{1,64}`.
fn is_minted(room: &str) -> bool {
    let Some(rest) = room.strip_prefix("meld-") else { return false };
    let Some((n, tail)) = rest.split_once('-') else { return false };
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && (1..=64).contains(&tail.len()) && tail.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_meld_room(room: &str) -> bool {
    standing::is_standing_room(room) || is_minted(room) || is_pair(room)
}

/// `_ROW_ROOM`: a meld room minted for one task row.
fn is_row_room(room: &str) -> bool {
    let Some(rest) = room.strip_prefix("meld-") else { return false };
    let Some((n, tail)) = rest.split_once('-') else { return false };
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let task = |s: &str| is_pair(s) && !s.starts_with("meld-0-pair-");
    match tail.split_once("--") {
        Some((head, slug)) => task(head) && (1..=64).contains(&slug.len()) && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        None => tail.rsplit_once('-').is_some_and(|(w, _)| w.len() <= 16 && !w.contains('-') && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())) && task(tail),
    }
}

/// `_receipts`: what `chat.read` answers for the rows it printed, for the rows one meld call showed.
fn receipts(room: &str, rows: &[Row], seen: &[(usize, Option<String>)]) -> Vec<Value> {
    let printed: Vec<(usize, &Row, Option<Line>)> = seen
        .iter()
        .filter(|(i, _)| *i < rows.len())
        .map(|(i, line)| (*i, &rows[*i], line.clone().map(|text| Line { text, partial: false })))
        .collect();
    if printed.is_empty() {
        return Vec::new();
    }
    vec![json!({"room": room, "receipt": crate::readop::receipt(&printed)})]
}

// --------------------------------------------------------------------------------------------------------- the verbs

/// One verb's answer before the receipts are built: its lines, notes, exit code, the rows the client signs, and what it read.
#[derive(Default)]
struct Answer {
    lines: Vec<String>,
    notes: Vec<String>,
    rc: i64,
    posts: Vec<Map<String, Value>>,
    recv_after: Option<String>,
    read: Option<(String, Vec<Row>, usize, Seen)>,
    extra: Vec<(String, PyJson)>,
}

fn said_lines(lines: Vec<String>) -> Answer {
    Answer { lines, ..Answer::default() }
}

/// `_door_notes`: each post's door note moved into the answer's notes, where its sender reads it.
fn door_notes(mut out: Answer) -> R<Answer> {
    for post in &mut out.posts {
        if let Some(Value::String(note)) = post.remove("note").filter(|n| n.as_str().is_some_and(|s| !s.is_empty())) {
            out.notes.push(note);
        }
    }
    Ok(out)
}

/// The words a flag is read from: those before a bare `--`, past which every word is text.
fn ahead(args: &[String]) -> &[String] {
    args.split(|a| a == "--").next().unwrap_or(args)
}

/// Words that are text, joined; a `--` that opens them is not part of it.
fn text_of(words: &[String]) -> String {
    words.strip_prefix(&["--".to_string()]).unwrap_or(words).join(" ")
}

fn help_asked(args: &[String], text_start: Option<usize>, valued: &[&str]) -> bool {
    let head = ahead(args);
    let mut named_at = None;
    let mut text_before = false;
    let mut i = 1;
    while i < head.len() {
        let word = head[i].as_str();
        if matches!(word, "-h" | "--help") {
            named_at.get_or_insert(i);
        } else if valued.contains(&word) {
            i += 1; // the value is the flag's, never a help ask and never text
        } else if text_start.is_some_and(|at| i >= at) {
            text_before = true;
        }
        i += 1;
    }
    match text_start {
        None => named_at.is_some(),
        Some(_) => named_at == Some(head.len() - 1) && !text_before,
    }
}

fn flag(args: &mut Vec<String>, name: &str) -> Option<String> {
    let i = ahead(args).iter().position(|a| a == name)?;
    let val = (i + 1 < args.len()).then(|| args.remove(i + 1));
    args.remove(i);
    val
}

/// Strip and validate explicit foreign fab target flags (`--project`, `--fabd-repo`) before `--`.
/// Returns the explicit `--project` value if supplied.
fn take_foreign_target(args: &mut Vec<String>, via: &str) -> R<Option<String>> {
    let mut kept = Vec::with_capacity(args.len());
    let (mut project, mut repo) = (None::<String>, false);
    let mut i = 0;
    while i < args.len() {
        let word = &args[i];
        if word == "--" {
            kept.extend_from_slice(&args[i..]);
            break;
        }
        let (is_project, flag_name, val) = if word == "--project" {
            if i + 1 >= args.len() {
                return Err(refused(format!("fleet chat {via}: --project wants a project name")));
            }
            i += 1;
            (true, "--project", args[i].as_str())
        } else if let Some(v) = word.strip_prefix("--project=") {
            (true, "--project", v)
        } else if word == "--fabd-repo" {
            if i + 1 >= args.len() {
                return Err(refused(format!("fleet chat {via}: --fabd-repo wants a repository name")));
            }
            i += 1;
            (false, "--fabd-repo", args[i].as_str())
        } else if let Some(v) = word.strip_prefix("--fabd-repo=") {
            (false, "--fabd-repo", v)
        } else {
            kept.push(word.clone());
            i += 1;
            continue;
        };
        if (is_project && project.is_some()) || (!is_project && repo) {
            return Err(refused(format!("fleet chat {via}: {flag_name} may be given at most once")));
        }
        if !agreement::is_valid_project(val) {
            return Err(refused(format!("fleet chat {via}: {flag_name} must name a valid fabd target, got {val:?}")));
        }
        if is_project {
            project = Some(val.to_string());
        } else {
            repo = true;
        }
        i += 1;
    }
    *args = kept;
    Ok(project)
}

fn switch(args: &mut Vec<String>, name: &str) -> bool {
    ahead(args).iter().position(|a| a == name).map(|i| args.remove(i)).is_some()
}

/// `_broadcast_refusal`: a broadcast token wakes nobody in a meld.
/// `_HOLDING_RE.match`: the text opens with `HOLDING:`.
fn holding(text: &str) -> bool {
    text.starts_with("HOLDING:")
}

fn broadcast_refusal(text: &str) -> R<()> {
    for token in at_tokens(text) {
        if crate::address::broadcast_token(&format!("@{token}")) {
            let word: String = token.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
            return Err(refused(t("broadcast", &[kv("token", word)])));
        }
    }
    Ok(())
}

/// `_say_text`: the chunk as it posts. A trailing diff context line is spaces only, so only an empty margin goes.
fn say_text(raw: &str, via: &str) -> R<String> {
    if raw.trim_matches(py_space).is_empty() {
        return Err(refuse(via, "say_empty", &[]));
    }
    let mut lines: Vec<&str> = raw.trim_end_matches('\n').split('\n').collect();
    let mut tail: Vec<&str> = Vec::new();
    while lines.len() > 1 && lines.last().is_some_and(|l| l.trim_matches(py_space).is_empty()) {
        tail.insert(0, lines.pop().unwrap_or_default());
    }
    let head = lines.join("\n").trim_start_matches(py_space).to_string();
    if tail.is_empty() {
        return Ok(head);
    }
    Ok(format!("{head}\n{}{}", tail.join("\n"), if raw.ends_with('\n') { "\n" } else { "" }))
}

impl Door<'_> {
    fn seal(&self, room: &str, text: &str, marker: Option<&str>) -> R<Map<String, Value>> {
        self.poster.seal(room, text, Some(&self.client), marker)
    }

    fn seal_hold_why(&self, room: &str, text: &str, marker: Option<&str>, hold_why: Option<String>) -> R<Map<String, Value>> {
        self.poster.seal_hold_why(room, text, Some(&self.client), marker, hold_why)
    }

    fn refuse(&self, key: &str, kw: Kw) -> Refused {
        refuse(&self.via, key, kw)
    }

    /// Where `invite`'s topic starts among `args`: `args[1]` is the peer word as ever, and each word after
    /// it is a peer too while it is an `@word` or a bare word naming a roster seat or live alias — the
    /// topic starts at the first word that is neither. The name set is `registered_names`, the same one
    /// `unknown_addressee_refusal` reads; an `@word` naming no seat still reaches `invitee` and refuses
    /// there as `unknown_seat`. With no roster readable the reading stays today's one word.
    fn invite_topic_at(&self, args: &[String]) -> usize {
        let (rows, failed) = crate::roster::roster_checked_shared(self.store);
        if failed {
            return 2;
        }
        let known: BTreeSet<String> = crate::roster::registered_names(&rows, now_s()).into_iter().map(|n| n.to_lowercase()).collect();
        let mut at = 2;
        while let Some(word) = args.get(at) {
            let peer = word.starts_with('@') || crate::names::canonical(word).is_some_and(|c| known.contains(&c));
            if !peer {
                break;
            }
            at += 1;
        }
        at
    }

    /// `_seat_word` + `_invitee`: the roster seat a verb's seat word names, or the refusal of the whole verb.
    fn invitee(&self, name: &str, verb: &str) -> R<String> {
        let word = name.trim_start_matches('@');
        let ok = !word.is_empty() && word.len() <= 64 && !word.starts_with('-') && word.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !ok {
            return Err(self.refuse("not_seat", &[kv("word", crate::render::py_repr(&json!(word)))]));
        }
        self.poster.resolve_seat(word).map_err(|why| {
            self.refuse("unknown_seat", &[kv("verb", verb), kv("why", why.strip_prefix("fleet chat: ").unwrap_or(&why))])
        })
    }

    /// `_eligible`: a review invite's check, from the seat domain's eligibility answer (`fleet chat seats --for TIP`).
    fn eligible(&self, tip: Option<&str>, invited: &[String]) -> R<Vec<String>> {
        let Some(tip) = tip else { return Ok(Vec::new()) };
        let got = (self.review)(tip, invited);
        let state = |p: &String| got.get(p).and_then(|g| g.get("state")).and_then(Value::as_str).unwrap_or("").to_string();
        let reason = |p: &String| got.get(p).and_then(|g| g.get("reason")).and_then(Value::as_str).unwrap_or("").to_string();
        let cant: Vec<String> = invited.iter().filter(|p| state(p) == "unavailable").map(|p| format!("@{}: {}", safe(p), reason(p))).collect();
        if !cant.is_empty() {
            return Err(self.refuse("invite_cannot_take", &[kv("tip", tip), kv("which", cant.join("; "))]));
        }
        let (mut unknown, mut queued): (ByReason, ByReason) = (Vec::new(), Vec::new());
        for p in invited {
            let code = got.get(p).and_then(|g| g.get("code")).and_then(Value::as_str);
            let bucket = match state(p).as_str() {
                "UNKNOWN" => &mut unknown,
                "eligible" if code == Some("busy") => &mut queued,
                _ => continue,
            };
            match bucket.iter_mut().find(|(r, _)| *r == reason(p)) {
                Some((_, peers)) => peers.push(p.clone()),
                None => bucket.push((reason(p), vec![p.clone()])),
            }
        }
        let line = |key: &str, (reason, peers): &(String, Vec<String>)| t(key, &[kv("peers", at_names(peers)), kv("reason", reason), kv("tip", tip)]);
        Ok(unknown.iter().map(|u| line("invite_review_unknown", u)).chain(queued.iter().map(|q| line("invite_review_queued", q))).collect())
    }

    /// `_stale_lines`: (lines, behind) for a review tip, from what the caller's checkout measured of it (client.stale).
    fn stale_lines(&self, tip: Option<&str>) -> (Vec<String>, bool) {
        let Some(tip) = tip.filter(|t| fleetd_infra::crypto::is_lower_hex(t, 40)) else { return (Vec::new(), false) };
        let short = &tip[..12];
        let got = self.client.get("stale").and_then(Value::as_object);
        let state = got.and_then(|g| g.get("state")).and_then(Value::as_str);
        let Some(got) = got.filter(|g| g.get("tip").and_then(Value::as_str) == Some(tip) && matches!(state, Some("current" | "stale" | "UNKNOWN"))) else {
            return (vec![t("tip_check_unknown", &[kv("tip", short), kv("why", "this fleet client measured nothing of it (one older than the check)")])], false);
        };
        if state == Some("UNKNOWN") {
            let why = got.get("why").filter(|w| crate::render::truthy(Some(w))).map(crate::render::py_str).unwrap_or_else(|| "no reason given".into());
            return (vec![t("tip_check_unknown", &[kv("tip", short), kv("why", safe(&why.chars().take(200).collect::<String>()))])], false);
        }
        let trunk: String = got.get("trunk").filter(|w| crate::render::truthy(Some(w))).map(crate::render::py_str).unwrap_or_else(|| "the trunk".into()).chars().take(80).collect();
        let mut out = Vec::new();
        if got.get("landed") == Some(&Value::Bool(true)) {
            out.push(t("tip_landed", &[kv("tip", short), kv("trunk", safe(&trunk))]));
        }
        let newer: Vec<&Map<String, Value>> = got.get("newer").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object)
            .filter(|c| c.get("sha").and_then(Value::as_str).is_some_and(|s| fleetd_infra::crypto::is_lower_hex(s, 40))).collect();
        let count = int_of(got.get("count")).filter(|&c| c >= newer.len() as i64).unwrap_or(newer.len() as i64);
        if state == Some("stale") && !newer.is_empty() {
            let tasks: Vec<String> = got.get("tasks").and_then(Value::as_array).into_iter().flatten().map(crate::render::py_str)
                .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())).collect();
            let r = newer[0].get("ref").filter(|w| crate::render::truthy(Some(w))).map(crate::render::py_str).unwrap_or_else(|| "its lane".into());
            let mut lane = safe(&r.chars().take(120).collect::<String>());
            if !tasks.is_empty() {
                lane += &format!(" ({})", tasks.iter().map(|t| format!("task/{t}")).collect::<Vec<_>>().join(", "));
            }
            let subject: String = rows_text(newer[0], "subject").chars().filter(|c| !"@[]|".contains(*c)).take(120).collect();
            let capped = if got.get("capped") == Some(&Value::Bool(true)) { "+" } else { "" };
            out.push(t("tip_stale", &[kv("lane", lane), kv("n", format!("{count}{capped}")), kv("s", if count == 1 { "" } else { "s" }), kv("tip", short),
                                       kv("newest", &rows_text(newer[0], "sha")[..12]), kv("subject", subject)]));
        }
        let behind = !out.is_empty();
        (out, behind)
    }

    /// `_participant_row`: a converge meld's immutable participant snapshot, from the client's facts or the seat record.
    fn participant(&self, name: &str) -> PyJson {
        let word = |k: &str| if name == self.seat { self.client.get(k).map(crate::render::py_str).unwrap_or_default().trim().chars().take(80).collect() } else { String::new() };
        let (mut fam, mut model): (String, String) = (word("family"), word("model"));
        let unknown = |s: &str| s.is_empty() || s == "UNKNOWN";
        if unknown(&fam) || unknown(&model) {
            if let Some(rec) = read_json(&self.store.global_dir.join("seats").join(format!("{name}.json"))).filter(|r| r.get("seat").and_then(Value::as_str) == Some(name)) {
                let text = |k: &str| rec.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(|s| s.chars().take(80).collect::<String>());
                if unknown(&fam) {
                    fam = text("family").unwrap_or(fam);
                }
                let raw = if rec.get("harness").and_then(Value::as_str) == Some("claude-proxy") { "upstream_model" } else { "model" };
                if unknown(&model) {
                    model = text(raw).unwrap_or(model);
                }
            }
        }
        let or_unknown = |s: String| if s.is_empty() { "UNKNOWN".to_string() } else { s };
        PyJson::Object(vec![("seat".into(), PyJson::str(name)), ("family".into(), PyJson::Str(or_unknown(fam))), ("model".into(), PyJson::Str(or_unknown(model)))])
    }

    /// `_invite`: the seed and the invite row, signed by the convener's client.
    #[allow(clippy::too_many_arguments)]
    fn invite(&self, peers: &str, topic: &str, into: Option<&str>, ring: Option<&str>, tip: Option<&str>, ask: Option<&str>, converging: bool, blind: bool, blind_window: Option<i64>, topic_tag: Option<&str>, coordinate: bool, share: Option<&str>) -> R<(String, Answer)> {
        let seat = self.seat.clone();
        let mut invited: Vec<String> = Vec::new();
        for raw in peers.replace(',', " ").split_whitespace() {
            let name = self.invitee(raw, "invite")?;
            if name == seat {
                return Err(self.refuse("invite_self", &[kv("seat", &seat)]));
            }
            if !invited.contains(&name) {
                invited.push(name);
            }
        }
        let topic = topic.trim_matches(py_space).to_string();
        if invited.is_empty() || topic.is_empty() {
            return Err(self.refuse(if invited.is_empty() { "invite_no_peer" } else { "invite_no_topic" }, &[]));
        }
        let unknown = self.eligible(tip, &invited)?;
        let everyone: BTreeSet<String> = invited.iter().cloned().chain([seat.clone()]).collect();
        let outside = self.outside_mentions(&topic, &everyone);
        if !outside.is_empty() {
            return Err(self.refuse("invite_mismatch", &[kv("addressed", at_names(&outside)), kv("pinned", pinned(&everyone))]));
        }
        broadcast_refusal(&topic)?;
        let mut epoch = now_s();
        if let Some(into) = into {
            if slug(into) != into || !(is_minted(into) || is_pair(into)) {
                return Err(self.refuse("invite_bad_room", &[kv("room", crate::render::py_repr(&json!(into)))]));
            }
            let held = Room::read(self.store, into)?;
            epoch = held.rows.iter().filter_map(|m| m.get("text").and_then(Value::as_str)).flat_map(all_epochs).map(|e| e + 1).fold(epoch, i64::max);
        }
        let room = into.map_or_else(|| {
            let cut: String = slug(&topic).chars().take(24).collect();
            let cut = cut.trim_matches('-');
            format!("meld-{epoch}-{}", if cut.is_empty() { "topic" } else { cut })
        }, str::to_string);
        let shown: Vec<String> = invited.iter().map(|p| safe(p)).collect();
        let team = if coordinate { self.coordinate_norms() } else { team_norms(self.poster.settings) };
        let window = blind.then(|| blind_window.unwrap_or(converge::DEFAULT_WINDOW_S));
        let mut norms = meeting::stamp(&team, tip, ask, converging, window);
        if let Some(tag) = topic_tag {
            norms += &format!(" topic={tag}");
        }
        if let Some(project) = share {
            norms += &format!(" share={project}");
        }
        let ring_text: String = ring.map(|r| r.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect()).unwrap_or_default();
        let c = [kv("via", &self.via), kv("room", &room), kv("epoch", epoch), kv("topic", &topic), kv("seat", &seat), kv("invited", invited.join(",")),
                 kv("peers", shown.join(",")), kv("ring", &ring_text), kv("norms", &norms), kv("window", window.unwrap_or(0))];
        let later = t(if coordinate { "seed_coordinate" } else if is_pair(&room) { "seed_pair" } else { "seed_design" }, &[]);
        let mut seed = t("seed", &[c.as_slice(), &[kv("later", later)]].concat());
        if converging {
            let participants: Vec<PyJson> = std::iter::once(&seat).chain(invited.iter()).map(|p| self.participant(p)).collect();
            seed = format!("{}| participants={} [HOLD]", seed.strip_suffix("[HOLD]").unwrap_or(&seed), pyjson::dumps(&PyJson::Array(participants)));
        }
        let (stale, behind) = self.stale_lines(tip);
        let mut row = shown.iter().map(|d| if ring.is_some() { d.clone() } else { format!("@{d}") }).collect::<Vec<_>>().join(" ");
        row += &t("invite_row", &c);
        if ring.is_some() {
            row += &t("invite_ring", &c);
        }
        if ask == Some("help") {
            row += &t("help_row", &c);
        }
        if converging {
            row += &t(if blind { "converge_blind_row" } else { "converge_row" }, &c);
        }
        if coordinate {
            row += &t("coordinate_row", &c);
        }
        if behind {
            row += &stale.iter().map(|l| format!(" || {l}")).collect::<String>();
        }
        let mut wake = Vec::new();
        let now = crate::readop::now_epoch() as f64;
        for (p, d) in invited.iter().zip(&shown) {
            let reach = if ring.is_some() { Ok(false) } else { stallwake::reach(self.poster, p, now) };
            wake.push(if self.poster.membership(p) != "JOINED" {
                t("wake_unrostered", &[c.as_slice(), &[kv("peer", d)]].concat())
            } else if let Err(why) = &reach {
                t("wake_unreachable", &[kv("why", safe(why)), kv("stall", team.stall_m())])
            } else if reach == Ok(true) {
                t("wake_midturn", &[c.as_slice(), &[kv("peer", d), kv("mid_turn", crate::beacons::MID_TURN)]].concat())
            } else {
                t(if ring.is_some() { "wake_ring" } else { "wake_row" }, &[c.as_slice(), &[kv("peer", d)]].concat())
            });
        }
        self.save_position(&room, &[], epoch, 0, None);
        let posts = vec![self.seal(&room, &seed, Some("HOLD"))?, self.seal(&room, &row, None)?];
        let held = Room::of(posts.iter().filter_map(|p| p.get("row").and_then(Value::as_object).cloned()).collect());
        let st = self.state(&held, epoch, 0);
        let mut lines = vec![t("invited", &c)];
        if converging {
            lines.push(t(if blind { "converge_blind_invited" } else { "converge_invited" }, &c));
        }
        if coordinate {
            lines.push(t("coordinate_invited", &c));
        }
        lines.extend(wake);
        lines.extend(unknown);
        lines.extend(stale);
        lines.push(self.next(&room, &held, &st, 0, Some(if blind { "converge_blind" } else if tip.is_some() { "wait_join_review" } else { "wait_join" })));
        Ok((room, Answer { lines, posts, ..Answer::default() }))
    }

    /// `_join_plan`: (the epoch, the READY's text, the lines), or a refusal.
    fn join_plan(&self, room_name: &str, want: Option<i64>, room: &Room) -> R<(i64, String, Vec<String>)> {
        let (epoch, convener) = match want {
            None => {
                let (e, c, _) = room.seed(None, true);
                (e, c)
            }
            Some(w) => (Some(w), Some(room.named_seed(room_name, w, &self.via)?.0)),
        };
        let Some(epoch) = epoch else { return Err(self.refuse("no_seed", &[kv("room", room_name)])) };
        let convener = convener.unwrap_or_default();
        let current = room.seat_epoch(&self.seat);
        let c = [kv("via", &self.via), kv("room", room_name), kv("seat", &self.seat), kv("epoch", epoch), kv("convener", safe(&convener)),
                 kv("current", current.map_or("None".into(), |c| c.to_string()))];
        // A seat whose latest join/leave event in this epoch is its own `[MELD-LEFT]` joins again: the READY it
        // posts is the later event `left_seats` reads, so the leave ends and the seat is back in. Without this the
        // leave is final for the epoch and a `say` after it would post a row every peer drops. The READY's words
        // differ from the first join's (`ready_again`) because the same words inside chat.dup_send_window_s are a
        // resend the post door refuses — and a rejoin inside the window is exactly the case this path serves.
        let rejoin = current == Some(epoch) && left_seats(room, epoch).contains_key(&self.seat);
        if convener == self.seat || (current.is_some_and(|c| c >= epoch) && !rejoin) {
            let key = if convener == self.seat { "join_own" } else if current == Some(epoch) { "join_same" } else { "join_past" };
            return Err(self.refuse(key, &c));
        }
        let mut lines = vec![t("joined", &c)];
        if rejoin {
            lines.push(t("rejoined", &c));
        }
        if room.seeds().len() > 1 {
            lines.push(t("log", &c));
        }
        Ok((epoch, t(if rejoin { "ready_again" } else { "ready" }, &c), lines))
    }

    fn join(&self, reference: &str) -> R<Answer> {
        let (room_name, want) = room_ref(reference, &self.via)?;
        let room = Room::read(self.store, &room_name)?;
        let (epoch, text, mut lines) = self.join_plan(&room_name, want, &room)?;
        self.save_position(&room_name, &[], epoch, 0, None);
        let post = self.seal(&room_name, &text, None)?;
        let after = room.with(post.get("row").and_then(Value::as_object).cloned());
        lines.push(self.next(&room_name, &after, &self.state(&after, epoch, 0), 0, None));
        Ok(Answer { lines, posts: vec![post], ..Answer::default() })
    }

    /// `leave` on a non-standing meld room (a converge or pair meld the seat joined): seal a `[MELD-LEFT]` that @-names
    /// the seat, so the room's others read the leave in status, and place this seat's delivery cursor at the room's
    /// current end. The room is the state: the left row is the record, and the cursor placed at the end is what stops
    /// the wake plane and owed reads from offering the room's rows to the seat again — it has stepped out. The
    /// standing-room leave (`pair::leave`) is unchanged.
    fn meld_leave(&self, reference: &str) -> R<Answer> {
        let (room_name, _want) = room_ref(reference, &self.via)?;
        let room = Room::read(self.store, &room_name)?;
        let epoch = room.seat_epoch(&self.seat);
        let Some(epoch) = epoch else {
            let c = [kv("via", &self.via), kv("room", &room_name), kv("seat", &self.seat)];
            return Err(self.refuse("no_state", &c));
        };
        let post = self.seal(&room_name, &format!("@{} [MELD-LEFT] seat={}", safe(&self.seat), safe(&self.seat)), None)?;
        // The room is the state: place this seat's delivery cursor at the room's current end, so the rows it leaves
        // behind (and the `[MELD-LEFT]` it just posted) are not owed back to it. The wake plane reads the seat's owed
        // through its cursor, so a cursor at the end means the room wakes the seat no more.
        let after = room.with(post.get("row").and_then(Value::as_object).cloned());
        place_at_end(self.store, &room_name, &self.seat, self.session.as_deref())?;
        let mut lines = tl("left", &[kv("room", &room_name)]);
        lines.push(self.next(&room_name, &after, &self.state(&after, epoch, 0), 0, None));
        Ok(Answer { lines, posts: vec![post], ..Answer::default() })
    }

    /// `_recv`: the next chunk from a member, at once; none is exit 3 (waiting, not an error).
    fn recv(&self, reference: &str) -> R<Answer> {
        let (room_name, want) = room_ref(reference, &self.via)?;
        let room = Room::read(self.store, &room_name)?;
        let epoch = room.seat_epoch(&self.seat);
        let c = [kv("via", &self.via), kv("room", &room_name), kv("epoch", epoch.map_or("None".into(), |e| e.to_string())),
                 kv("want", want.map_or("None".into(), |w| w.to_string()))];
        let Some(epoch) = epoch else { return Err(self.refuse("no_state", &c)) };
        if let Some(w) = want {
            if room.seed(Some(w), false).2.is_none() {
                return Err(refused(format!("fleet chat {}: {}", self.via, room.no_epoch(&room_name, w, ""))));
            }
            if w != epoch {
                return Err(self.refuse("recv_other", &c));
            }
        }
        let idx = self.position(&room_name, &room.rows, epoch);
        let mut st = self.state(&room, epoch, idx);
        match status(&st) {
            "aborted" => {
                return Err(refused(format!("fleet chat {}: {}\n{}", self.via, t("recv_aborted", &c), self.next(&room_name, &room, &st, idx, None))));
            }
            s @ ("done-mutual" | "peer-done") => {
                let said = if s == "done-mutual" {
                    t("recv_done-mutual", &[c.as_slice(), &[kv("outcome", self.sealed_outcome(&room_name, &room, &st))]].concat())
                } else {
                    let who = names(&sorted(&st.done), ", ");
                    t("recv_peer-done", &[c.as_slice(), &[kv("who", if who.is_empty() { "the peer".into() } else { who })]].concat())
                };
                return Ok(said_lines(vec![said, self.next(&room_name, &room, &st, idx, None)]));
            }
            _ => {}
        }
        let mut got = self.chunk(&room_name, &room, &mut st, idx);
        let mut key = None;
        let open = self.side_open(&room_name, &room, &st);
        // The rows this read passes, handed over even as the meeting ends; an open side is shown every unanswered one.
        let mut lines = Vec::new();
        for i in self.after_close(&room, &st).into_iter().filter(|&i| (idx..got.next).contains(&i) || open && got.rc.is_none()) {
            let (line, claim) = self.handed(&room_name, &room, &st, i);
            lines.push(line);
            got.seen.extend(claim);
        }
        if !lines.is_empty() {
            if open {
                key = Some("reopened");
            } else {
                lines.push(t("after_close_over", &[]));
            }
            if got.rc.is_none() {
                got.lines = if open { self.ignored(&got.ignored, &st.accept) } else { self.nothing_lines(&room_name, &room, &st, &got.ignored, 0) };
                got.rc = Some(0);
            }
            lines.append(&mut got.lines);
            got.lines = lines;
        }
        self.save_position(&room_name, &room.rows, epoch, got.next, None);
        let read = Some((room_name.clone(), room.rows.clone(), got.next, self.pair_claims(&room, epoch, idx).into_iter().chain(got.seen).collect()));
        let (rc, mut lines) = match got.rc {
            Some(rc) => (rc, got.lines),
            None => (EXIT_NOTHING, self.nothing_lines(&room_name, &room, &st, &got.ignored, got.late)),
        };
        lines.push(self.next(&room_name, &room, &st, got.next, key));
        Ok(if rc == 0 { Answer { lines, read, ..Answer::default() } } else { Answer { notes: lines, rc, read, ..Answer::default() } })
    }

    /// `_again`: (lines, [(index, line)]) of the rows among the first `upto` that the seat's delivery cursor still owes it
    /// (delivery.rs `owed`) and this call neither printed nor claims, printed again oldest first, so a refused receipt or a row the
    /// door never prints cannot hold back every row after it. `left`: (bytes, lines) of one whole read the call's own lines leave.
    /// A row that does not fit is named with the read that delivers it, and the pass stops there, as the cursor does.
    fn again(&self, room: &str, rows: &[Row], upto: usize, claimed: &BTreeSet<usize>, left: (i64, i64)) -> (Vec<String>, Seen) {
        if upto == 0 {
            return (Vec::new(), Vec::new());
        }
        let law = crate::needs_act::Law::of(self.poster.settings);
        let sc = crate::deliverable::seat_scope(self.store, &self.seat, crate::readop::now_epoch());
        let owed = match crate::delivery::owed(
            self.store,
            &law,
            room,
            &self.seat,
            self.session.as_deref(),
            &sc,
        ) {
            Ok(owed) => owed,
            Err(_) => return (Vec::new(), Vec::new()),
        };
        if owed.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let at = self.cursor_index(room, rows);
        let mut place: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, row) in rows.iter().enumerate().take(upto.min(rows.len())).skip(at.min(rows.len())) {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                place.entry(id).or_insert(i);
            }
        }
        let mut want: Vec<usize> = owed.iter().filter_map(|(row, _, _)| row.as_ref()?.get("id").and_then(Value::as_str).and_then(|id| place.get(id).copied())).filter(|i| !claimed.contains(i)).collect();
        want.sort_unstable();
        let (mut lines, mut shown, (mut bytes, mut height)) = (Vec::new(), Vec::new(), left);
        let full = (crate::render::FULL_BYTES, crate::render::FULL_LINES);
        for (n, &i) in want.iter().enumerate() {
            let text = rows[i].get("text").and_then(Value::as_str).unwrap_or("");
            let row = t("again_row", &[kv("room", room), kv("who", safe(&rows_text(&rows[i], "from"))), kv("text", text)]);
            let line = if shown.is_empty() { format!("{}\n{row}", t("again_head", &[kv("room", room)])) } else { row.clone() };
            let (cost, tall) = crate::render::size(&line);
            if cost as i64 > bytes || tall as i64 > height {
                let id = rows[i].get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("?");
                let c = [kv("n", want.len() - n), kv("room", room), kv("id", id), kv("kib", full.0 / 1024), kv("lines", full.1)];
                let fits = cost <= full.0 / 2 && tall <= full.1 / 2;
                let key = if crate::render::whole(&[Some(row.as_str())]) == 0 { "again_never" } else if fits { "again_more" } else { "again_long" };
                lines.push(t(key, &c));
                break;
            }
            bytes -= cost as i64;
            height -= tall as i64;
            lines.extend(line.split('\n').map(str::to_string));
            shown.push((i, Some(line)));
        }
        (lines, shown)
    }

    /// `_pair_claims`: the door's own invite and READY rows of this epoch behind the cursor, read silently. With no
    /// session there is no cursor and nothing to claim; no read before receipts ran here, so nothing is carried.
    fn pair_claims(&self, room: &Room, epoch: i64, idx: usize) -> Vec<(usize, Option<String>)> {
        if self.session.is_none() {
            return Vec::new();
        }
        (0..idx.min(room.said.len())).filter(|&i| room.said[i].as_ref().is_some_and(|s| protocol(s, &self.seat, epoch))).map(|i| (i, None)).collect()
    }
}

/// Every `[MELD e:N]` / `[MELD-INVITE e:N]` stamp a text quotes (`_EPOCH_RE.findall`).
fn all_epochs(text: &str) -> Vec<i64> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("[MELD") {
        if let Some(e) = epoch_stamp(&rest[i..]).filter(|_| rest[i..].starts_with("[MELD e:") || rest[i..].starts_with("[MELD-INVITE e:")) {
            out.push(e);
        }
        rest = &rest[i + 5..];
    }
    out
}

impl Door<'_> {
    /// `_done_refusal`: a closing line with a block is read by the one parser the agreement reads it with, in every room,
    /// and a room named for a task owes one. A design meld closes with no block.
    fn done_refusal(&self, room: &str, text: &str, seed: &str, at: Option<(i64, &Room)>) -> Option<String> {
        // A coordinate meld's DONE is the whole answer: no outcome block is owed, whatever room it was invited into.
        if coordinate::is_coordinate(seed) {
            return None;
        }
        let (parsed, why) = meldblock::parse_outcome(text);
        let why = why.unwrap_or_default();
        if let Some((epoch, held)) = at.filter(|_| why == meldblock::NO_BLOCK) {
            let asked = held.reviewers(Some(epoch));
            if !asked.is_empty() && !has(&asked, &self.seat) && !has(&conveners(seed), &self.seat) {
                return None;
            }
        }
        let chain = seed.contains("(chain ") || seed.contains("opening-chain=");
        let ready = || self.ready_line(room, at.map(|(e, _)| e), None, false);
        if (parsed.is_some() || why == meldblock::NO_BLOCK) && converge::is_converge(seed) {
            // A blind room's AGREED waits for the REVEAL (converge.py).
            let revealed = match at {
                Some((epoch, held)) if converge::blind_window(seed).is_some_and(|w| w != 0) => {
                    let (parties, _) = blind_parties_of(held, epoch, conveners(seed).last().map(String::as_str), &invited(seed));
                    converge::state(&self.converge_rows(held), epoch, &parties).1
                }
                _ => true,
            };
            let refusal = match &parsed {
                None => Some("a converge meld closes with a MELD OUTCOME block (AGREED on the exact tip, or SPLIT/RESEARCH)"),
                Some(p) if p.get("outcome").map(String::as_str) == Some("AGREED") && !revealed => {
                    Some("a blind converge meld cannot close AGREED before the REVEAL")
                }
                Some(_) => None,
            };
            if let Some(refusal) = refusal {
                return Some(t("converge_done_refused", &[kv("room", room), kv("why", refusal), kv("agree", ready())]));
            }
        }
        if parsed.is_some() || (why == meldblock::NO_BLOCK && !(is_pair(room) || is_row_room(room) || chain)) {
            return None;
        }
        let plain = why.replace(&format!(" — the block is one line: {}", meldblock::OUTCOME_LINE), "");
        let what = if is_pair(room) { "pair" } else if seed.contains("(chain ") { "chain" } else { "cited" };
        Some(t("outcome_refused", &[kv("room", room), kv("what", t(&format!("owes_{what}"), &[])), kv("plain", plain), kv("agree", ready())]))
    }

    fn ready_line(&self, name: &str, epoch: Option<i64>, tip: Option<&str>, author: bool) -> String {
        let room = Room::read(self.store, name).unwrap_or_else(|_| Room::of(Vec::new()));
        let at = epoch.or_else(|| room.seat_epoch(&self.seat)).or_else(|| room.seed(None, false).0);
        let (_, convener, seed) = room.seed(at, false);
        let held = closes(&room, at).into_values().filter_map(|(i, _, b)| Some((i, b?)))
            .filter(|(_, b)| b.get("outcome").map(String::as_str) == Some("AGREED") && b.contains_key("falsifiers"))
            .max_by_key(|(i, _)| *i).map(|(_, b)| b);
        let get = |k: &str| held.as_ref().and_then(|b| b.get(k).cloned());
        let tip = meldblock::outcome_tip(tip).or_else(|| get("tip")).or_else(|| self.seed_norms(seed.as_deref().unwrap_or("")).tip).unwrap_or_else(|| "SHA".into());
        let run = at.map_or_else(|| name.to_string(), |e| format!("{name}@{e}"));
        let line = meldblock::agree_line(&run, &tip, author || convener.is_some_and(|c| c == self.seat),
            &get("bar").unwrap_or_else(|| "main no redder".into()), &get("falsifiers").unwrap_or_else(|| "unit tests".into()),
            &meldblock::room_next(&room.reviewers(at), &tip));
        let tip_form = if tip == "SHA" { format!("\n  {}", t("tip_form", &[])) } else { String::new() };
        format!("{line}\n  {}{tip_form}", t("finding_form", &[]))
    }

    #[allow(clippy::too_many_arguments)]
    fn close_row(&self, room: &str, epoch: i64, mention: &str, text: &str, marker: &str, seed: &str, held: &Room, hold_why: Option<String>) -> R<Map<String, Value>> {
        let row = format!("{mention}[MELD e:{epoch}] {text} [{marker}]");
        if marker == "DONE" {
            if let Some(why) = self.done_refusal(room, &row, seed, Some((epoch, held))) {
                return Err(refused(format!("fleet chat {}: {why}", self.via)));
            }
        }
        self.seal_hold_why(room, &row, Some(marker), hold_why)
    }

    /// `_say_past`: a close into a meld this seat has moved past; its live one is untouched.
    #[allow(clippy::too_many_arguments)]
    fn say_past(&self, room_name: &str, room: &Room, epoch: i64, seed: &str, convener: &str, marker: &str, text: &str, hold_why: Option<String>) -> R<Answer> {
        let c = [kv("room", room_name), kv("epoch", epoch), kv("marker", marker), kv("seat", &self.seat)];
        let parties: BTreeSet<String> = std::iter::once(convener.to_string()).chain(invited(seed)).collect();
        if !matches!(marker, "DONE" | "ABORT") {
            return Err(self.refuse("past_floor", &c));
        }
        // Same leave as the live epoch's: a close posted after the seat's `[MELD-LEFT]` is inert to every peer.
        if left_seats(room, epoch).contains_key(&self.seat) {
            return Err(self.refuse("say_left", &[c.as_slice(), &[kv("via", &self.via)]].concat()));
        }
        let closes: Vec<(&str, &str)> = room.said().filter(|s| parties.contains(&s.from) && s.epoch == Some(epoch)).filter_map(|s| s.marker.filter(|m| matches!(*m, "DONE" | "ABORT")).map(|m| (s.from.as_str(), m))).collect();
        let done: BTreeSet<&str> = closes.iter().filter(|(_, m)| *m == "DONE").map(|(f, _)| *f).collect();
        let why = if closes.iter().any(|(_, m)| *m == "ABORT") {
            Some("past_aborted")
        } else if parties.iter().all(|p| done.contains(p.as_str())) {
            Some("past_sealed")
        } else if closes.iter().any(|(f, _)| *f == self.seat) {
            Some("past_again")
        } else {
            None
        };
        if let Some(why) = why {
            return Err(self.refuse(why, &c));
        }
        if converge::is_converge(seed) {
            cases::extract_case_lines(text).map_err(|why| self.refuse("case_malformed", &[kv("why", why)]))?;
        }
        let mention: String = parties.iter().filter(|p| **p != self.seat).map(|p| format!("@{} ", safe(p))).collect();
        let post = self.close_row(room_name, epoch, &mention, text, marker, seed, room, hold_why)?;
        let mut lines = vec![t("past_said", &c)];
        if marker == "DONE" && converge::is_converge(seed) {
            if let Some(closing_row) = post.get("row").and_then(Value::as_object) {
                match self.write_close_cases(room_name, epoch, &room.rows, Some(closing_row), None) {
                    Ok(Some(summary)) => lines.push(t(
                        "cases_written",
                        &[
                            kv("path", &summary.path),
                            kv("open", summary.open_count),
                            kv("placed", summary.placed_count),
                            kv("refused", summary.refused_count),
                            kv("total", summary.total_count),
                            kv("room", room_name),
                            kv("via", &self.via),
                        ],
                    )),
                    Ok(None) => {}
                    Err(why) => lines.push(t("cases_unwritten", &[kv("room", room_name), kv("epoch", epoch), kv("why", why)])),
                }
            }
        }
        Ok(Answer { lines, posts: vec![post], ..Answer::default() })
    }

    /// `_converge_say`: a say in a blind converge meld's first round, as the answer it posts, or None for the say's ordinary
    /// path (not blind, the reveal already out, or a close). A party's first chunk is its DIAGNOSIS: its text goes to its blind
    /// room, the meld room gets the sealed row that wakes nobody, and the say that seals the last required party's diagnosis
    /// posts the REVEAL with every diagnosis in it.
    #[allow(clippy::too_many_arguments)]
    fn converge_say(&self, room_name: &str, epoch: i64, marker: &str, text: &str, st: &St, room: &Room, hold_why: Option<String>) -> R<Option<Answer>> {
        let c = [kv("via", &self.via), kv("room", room_name), kv("epoch", epoch), kv("seat", safe(&self.seat)), kv("marker", converge::MARKER)];
        let Some(window) = st.blind else {
            if marker == converge::MARKER {
                return Err(self.refuse("converge_marker_outside", &c));
            }
            return Ok(None);
        };
        let (parties, req) = self.blind_parties(room, st);
        let (sealed, revealed) = converge::state(&self.converge_rows(room), epoch, &parties);
        if revealed {
            if marker == converge::MARKER {
                return Err(self.refuse("converge_revealed", &c));
            }
            return Ok(None);
        }
        if matches!(marker, "DONE" | "ABORT") {
            return Ok(None);
        }
        if !has(&parties, &self.seat) {
            return Err(self.refuse("converge_not_party", &[c.as_slice(), &[kv("parties", pinned(&parties))]].concat()));
        }
        if has(&sealed, &self.seat) {
            return Err(self.refuse("converge_already_in", &[c.as_slice(), &[kv("window", window)]].concat()));
        }
        broadcast_refusal(text)?;
        let mut sealed = sealed;
        sealed.push(self.seat.clone());
        let n = req.iter().filter(|p| has(&sealed, p)).count();
        let diagnosis = converge::diagnosis_row(epoch as i128, &self.seat, text);
        let mut blind = self.seal_hold_why(&converge::blind_room(room_name, epoch as i128, &self.seat), &diagnosis, None, hold_why)?;
        let dropped = blind.get_mut("row").and_then(Value::as_object_mut).and_then(|r| r.remove("addressees")).is_some();
        if dropped {
            let sign = blind.get("row").map(crate::store::canonical_row_bytes).transpose().map_err(|e| refused(format!("chat.post: {e}")))?.unwrap_or_default();
            blind.insert("sign_hex".into(), json!(fleetd_infra::crypto::hex_encode(&sign)));
        }
        let mut posts = vec![blind, self.seal(room_name, &converge::sealed_row(epoch as i128, &self.seat, n, req.len()), Some("HOLD"))?];
        let mut lines = vec![t("converge_said", &[c.as_slice(), &[kv("n", n), kv("of", req.len())]].concat())];
        if n == req.len() {
            let mut pending = Map::new();
            pending.insert("from".into(), json!(self.seat));
            pending.insert("text".into(), json!(diagnosis));
            pending.insert("blind".into(), json!(true));
            let got = self.diagnoses(room_name, epoch, &sealed, Some((&self.seat, text)));
            let reveal = self.reveal_with_pack(room_name, epoch, &got, &parties, &self.seat, "every invited party is in", &room.rows, &[pending]) + " [YIELD]";
            posts.push(self.seal(room_name, &reveal, Some("YIELD"))?);
            lines.push(t("converge_revealing", &c));
            lines.push(reveal);
        }
        let after = room.with(posts.iter().filter(|p| p.get("room").and_then(Value::as_str) == Some(room_name)).filter_map(|p| p.get("row").and_then(Value::as_object).cloned()));
        let now = self.state(&after, epoch, after.rows.len());
        lines.push(self.next(room_name, &after, &now, after.rows.len(), None));
        Ok(Some(Answer { posts, lines, ..Answer::default() }))
    }

    /// `converge.diagnoses`: (seat, its diagnosis text) for each seat whose blind room holds one at `epoch`, the newest each
    /// wrote; `pending`, a diagnosis this call is about to post.
    fn diagnoses(&self, room: &str, epoch: i64, seats: &[String], pending: Option<(&str, &str)>) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for seat in seats {
            if let Some((_, text)) = pending.filter(|(who, _)| cf(who) == cf(seat)) {
                out.push((seat.clone(), text.to_string()));
                continue;
            }
            let got = read_checked(self.store, &converge::blind_room(room, epoch as i128, seat));
            if let Some(fault) = &got.fault {
                out.push((seat.clone(), format!("[diagnosis unreadable: {fault}]")));
                continue;
            }
            let said = got.rows.iter().rev().map(|r| (rows_text(r, "text"), rows_text(r, "from"))).find(|(text, from)| cf(from) == cf(seat) && pack::diag_epoch(text) == Some(epoch));
            if let Some((text, _)) = said {
                let end = pack::diag_match(&text).map_or(0, |(_, end)| end);
                out.push((seat.clone(), text[end..].trim().to_string()));
            }
        }
        out
    }

    /// `converge.reveal_row`: every party @-named once (the sender excepted), each take whole, the round's next move, then the
    /// round's ROUND PACK line when one was built.
    fn reveal_row(room: &str, epoch: i64, got: &[(String, String)], parties: &[String], sender: &str, why: &str, pack: Option<&str>) -> String {
        let mut named: Vec<&String> = parties.iter().filter(|p| !p.is_empty() && p.as_str() != sender).collect();
        named.sort_by_key(|p| cf(p));
        let mention = named.iter().map(|p| format!("@{p}")).collect::<Vec<_>>().join(" ");
        let head = format!("{mention} [MELD e:{epoch}] REVEAL converge round 1 ({why}): {} diagnosis(es)", got.len());
        let mut parts = vec![head.trim().to_string()];
        if got.is_empty() {
            parts.push("no diagnosis came in before the window closed".into());
        }
        parts.extend(got.iter().map(|(seat, text)| format!("--- DIAGNOSIS {seat} ({}) ---\n{text}", converge::blind_room(room, epoch as i128, seat))));
        parts.push("NEXT: say whose take is best; that seat makes this round's fixes and the others read them. When nobody can find a problem, close AGREED on the exact tip; else the best critique makes the next round's fixes.".into());
        parts.extend(pack.map(str::to_string));
        parts.join("\n\n")
    }

    /// `converge.reveal_with_pack`: the REVEAL's text with this round's ROUND PACK line, built from the room's rows, the takes
    /// about to be shown and the REVEAL itself.
    #[allow(clippy::too_many_arguments)]
    fn reveal_with_pack(&self, room: &str, epoch: i64, got: &[(String, String)], parties: &[String], sender: &str, why: &str, rows: &[Row], pending: &[Row]) -> String {
        let text = Self::reveal_row(room, epoch, got, parties, sender, why, None);
        let mut more = pending.to_vec();
        let mut me = Map::new();
        me.insert("from".into(), json!(sender));
        me.insert("text".into(), json!(text));
        more.push(me);
        match self.pack_line(room, Some(epoch), rows, &more, self.cwd()) {
            Some(line) => Self::reveal_row(room, epoch, got, parties, sender, why, Some(&line)),
            None => text,
        }
    }

    fn stale_run_refusal(&self, room_name: &str, read: &Room, want: Option<i64>, marker: &str) -> R<()> {
        let (Some(current), newest_convener, newest_seed) = read.seed(None, false) else {
            return Ok(());
        };
        let seat_epoch = read.seat_epoch(&self.seat);
        let target = match want {
            None => match seat_epoch {
                Some(e) if e < current => e,
                _ => return Ok(()),
            },
            Some(w) if w < current && !seat_epoch.is_some_and(|e| e > w) => {
                let in_current = newest_convener.as_deref().is_some_and(|c| cf(c) == cf(&self.seat))
                    || newest_seed.as_deref().is_some_and(|s| has(&invited(s), &self.seat));
                if in_current { w } else { return Ok(()) }
            }
            Some(_) => return Ok(()),
        };
        Err(self.refuse(
            "say_older_run",
            &[
                kv("room", room_name),
                kv("via", &self.via),
                kv("older", target),
                kv("current", current),
                kv("marker", marker),
            ],
        ))
    }

    /// `_say`: one chunk with its marker. A seat not yet in the meld joins it first.
    fn say(&self, reference: &str, marker: &str, raw: &str) -> R<Answer> {
        self.say_in_project(reference, marker, raw, None, None)
    }

    fn say_in_project(&self, reference: &str, marker: &str, raw: &str, explicit_project: Option<&str>, hold_why: Option<String>) -> R<Answer> {
        let (room_name, want) = room_ref(reference, &self.via)?;
        let marker = marker.to_uppercase();
        if !MARKERS.contains(&marker.as_str()) && marker != converge::MARKER {
            return Err(self.refuse("marker", &[]));
        }
        let read = Room::read(self.store, &room_name)?;
        let mut epoch = read.seat_epoch(&self.seat);
        let (mut posts, mut out) = (Vec::new(), Vec::new());
        if let Some(w) = want {
            let (convener, seed) = read.named_seed(&room_name, w, &self.via)?;
            if epoch.is_some_and(|e| e > w) {
                return self.say_past(&room_name, &read, w, &seed, &convener, &marker, &say_text(raw, &self.via)?, hold_why);
            }
        }
        self.stale_run_refusal(&room_name, &read, want, &marker)?;
        let mut room = Room::of(read.rows.clone());
        if epoch.is_none_or(|e| want.is_some_and(|w| e < w)) {
            let (e, ready, joined) = self.join_plan(&room_name, want, &read)?;
            self.save_position(&room_name, &[], e, 0, None);
            out.push(t("auto_joined", &[]));
            out.extend(joined);
            let post = self.seal(&room_name, &ready, None)?;
            room = room.with(post.get("row").and_then(Value::as_object).cloned());
            posts.push(post);
            epoch = Some(e);
        }
        let epoch = epoch.unwrap_or_default();
        let idx = self.position(&room_name, &read.rows, epoch);
        let st = self.state(&room, epoch, idx);
        let s = status(&st);
        if over(&st) {
            return Err(self.refuse(&format!("say_{s}"), &[kv("room", &room_name)]));
        }
        // A seat that left this epoch is out of it: every peer's replay drops its rows past the leave, so a say
        // answered success here would reach nobody. Refuse and name the way back (join again).
        if st.left.contains_key(&self.seat) {
            return Err(self.refuse("say_left", &[kv("room", &room_name), kv("epoch", epoch), kv("seat", &self.seat), kv("via", &self.via)]));
        }
        let mut text = say_text(raw, &self.via)?;
        let mut members = self.members(&room, &st);
        members.remove(&self.seat);
        if st.converge {
            cases::extract_case_lines(&text).map_err(|why| self.refuse("case_malformed", &[kv("why", why)]))?;
            let facts = converge::contest_lines(&text).map_err(|why| self.refuse("contest_malformed", &[kv("why", why)]))?;
            let mut parties: Vec<String> = st.convener.iter().cloned().chain(st.invited.iter().cloned()).collect();
            for s in room.said().filter(|s| s.ready == Some(epoch) && s.epoch == Some(epoch) && s.marker.is_none()) {
                if !has(&parties, &s.from) {
                    parties.push(s.from.clone());
                }
            }
            for fact in &facts {
                let kind = fact.get("kind").and_then(Value::as_str).unwrap_or("");
                let named = fact.get("seat").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "best" | "built") && !has(&parties, named) {
                    return Err(self.refuse("contest_participant", &[kv("seat", named)]));
                }
            }
            text = self.typed_contests(raw, &text);
        }
        if let Some(blind) = self.converge_say(&room_name, epoch, &marker, &text, &st, &room, hold_why.clone())? {
            posts.extend(blind.posts);
            out.extend(blind.lines);
            return Ok(Answer { posts, lines: out, ..Answer::default() });
        }
        let (kept, quoted) = self.quote_rule(&text, &st);
        text = kept;
        if marker == "HOLD" && self.review_tip(&st).is_some() && !holding(text.trim_matches(py_space)) && crate::holdclass::parse_hold_class(&text).is_none() {
            return Err(self.refuse("hold_class_required", &[]));
        }
        let span = room.epoch_span(epoch);
        let mut closed: BTreeSet<String> = st.done.intersection(&members).cloned().collect();
        closed.extend(room.said.iter().enumerate().filter_map(|(i, s)| s.as_ref().filter(|s| members.contains(&s.from) && Room::row_in_epoch(span, epoch, i, s) && s.marker == Some("DONE")).map(|s| s.from.clone())));
        if matches!(marker.as_str(), "YIELD" | "HOLD") {
            let answered: BTreeSet<String> = room
                .said
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.as_ref().filter(|s| Room::row_in_epoch(span, epoch, i, s) && matches!(s.marker, Some("DONE" | "ABORT"))).map(|s| cf(&s.from)))
                .collect();
            let mut present = members.clone();
            present.insert(self.seat.clone());
            present.extend(st.convener.iter().cloned());
            let readers_open = st.invited.iter().any(|seat| {
                let key = cf(seat);
                present.iter().any(|m| cf(m) == key) && !answered.contains(&key)
            });
            if !members.is_empty() && members.is_subset(&closed) && !readers_open {
                let key = if self.review_tip(&st).is_some() { "close_review" } else { "close" };
                return Err(refused(format!("fleet chat {}: {}\n{}", self.via, t("peer_closed", &[kv("room", &room_name), kv("who", pinned(&closed)), kv("marker", &marker)]),
                                           self.next(&room_name, &room, &st, idx, Some(key)))));
            }
            broadcast_refusal(&text)?;
        }
        let mention: String = if marker == "HOLD" {
            String::new()
        } else {
            let turns = self.turns(&room, &st);
            members.iter().filter(|p| !closed.contains(*p) && !turns.get(*p).is_some_and(|(k, _)| matches!(k.as_str(), "DONE" | "ABORT"))).map(|p| format!("@{} ", safe(p))).collect()
        };
        if st.converge && matches!(marker.as_str(), "YIELD" | "HOLD" | "DONE") {
            text = self.with_tip_line(&room_name, &room.rows, epoch, &text, &marker, &mention);
        }
        let post = self.close_row(&room_name, epoch, &mention, &text, &marker, &st.seed, &room, hold_why)?;
        let row_id = post.get("row").and_then(|r| r.get("id")).and_then(Value::as_str).unwrap_or("").to_string();
        posts.push(post);
        out.push(t("said", &[kv("room", &room_name), kv("epoch", epoch), kv("seat", &self.seat), kv("marker", &marker)]));
        out.extend(quoted);
        if marker == "DONE" {
            out.push(t("said_done", &[kv("room", &room_name)]));
            if st.converge {
                if let Some(closing_row) = posts.last().and_then(|p| p.get("row")).and_then(Value::as_object) {
                    match self.write_close_cases(&room_name, epoch, &room.rows, Some(closing_row), explicit_project) {
                        Ok(Some(summary)) => out.push(t(
                            "cases_written",
                            &[
                                kv("path", &summary.path),
                                kv("open", summary.open_count),
                                kv("placed", summary.placed_count),
                                kv("refused", summary.refused_count),
                                kv("total", summary.total_count),
                                kv("room", &room_name),
                                kv("via", &self.via),
                            ],
                        )),
                        Ok(None) => {}
                        Err(why) => out.push(t("cases_unwritten", &[kv("room", &room_name), kv("epoch", epoch), kv("why", why)])),
                    }
                }
            }
        }
        let (news, seen, after) = self.news(&room_name, &read, &st, epoch, idx, &row_id);
        let rows = read.with(posts.iter().filter_map(|p| p.get("row").and_then(Value::as_object).cloned()));
        let now = self.state(&rows, epoch, after);
        out.extend(news);
        out.push(self.next(&room_name, &rows, &now, after, None));
        Ok(Answer { lines: out, posts, read: Some((room_name.clone(), read.rows.clone(), idx.max(after), self.pair_claims(&read, epoch, idx).into_iter().chain(seen).collect())), ..Answer::default() })
    }

    /// The say's CONTEST lines as typed row metadata: the server, not the prose, stamps the caller's family and model.
    fn typed_contests(&self, raw: &str, text: &str) -> String {
        if !raw.lines().any(|l| l.starts_with("CONTEST: ")) {
            return text.to_string();
        }
        let witness = |k: &str| self.client.get(k).map(crate::render::py_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "UNKNOWN".into()).chars().take(80).collect::<String>();
        raw.split('\n')
            .map(|line| match line.strip_prefix("CONTEST: ").filter(|j| !j.is_empty()).and_then(pyjson::loads).filter(|v| matches!(v, PyJson::Object(_))) {
                Some(mut doc) => {
                    doc.set("family", PyJson::str(&witness("family")));
                    doc.set("model", PyJson::str(&witness("model")));
                    format!("CONTEST: {}", pyjson::dumps(&doc))
                }
                None => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `_quote_rule`: under the team's quote rule a numbered finding on a commit must quote a line of that change. The tip's
    /// diff is read in the caller's checkout, which this resident does not open, so a finding it would check is said unread.
    fn quote_rule(&self, text: &str, st: &St) -> (String, Option<String>) {
        let n = self.seed_norms(&st.seed);
        let Some(tip) = n.tip.filter(|_| n.quote == Some(true) && meeting::has_finding(text)) else { return (text.to_string(), None) };
        let root = self.client.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).unwrap_or(".");
        let Some((lines, paths)) = tip_lines(root, &tip) else { return (text.to_string(), Some(t("quote_unread", &[kv("tip", &tip[..12])]))) };
        let (marked, unquoted) = meeting::quote_check_lines(text, &lines, &paths);
        if unquoted == 0 {
            return (text.to_string(), None);
        }
        (marked, Some(t("quote_marked", &[kv("n", unquoted), kv("tip", &tip[..12])])))
    }

    /// `_news`: what the members said since this seat last read, so a turn is one call. The read moves only once this say's
    /// own row is in the room.
    fn news(&self, room_name: &str, room: &Room, st: &St, epoch: i64, idx: usize, row_id: &str) -> (Vec<String>, Seen, usize) {
        let mut st = st.clone();
        let (mut lines, mut seen, mut i) = (Vec::new(), Vec::new(), idx);
        while i < room.rows.len() {
            let got = self.chunk(room_name, room, &mut st, i);
            lines.extend(got.lines);
            seen.extend(got.seen);
            i = got.next;
            if got.rc != Some(0) {
                break;
            }
        }
        if i > idx {
            self.save_position(room_name, &room.rows, epoch, idx, Some((i, row_id)));
        }
        let lines = if lines.is_empty() { lines } else { std::iter::once(t("since_read", &[])).chain(lines).collect() };
        (lines, seen, i)
    }

    /// `_agree`: one seat's AGREED block by named fields, checked before it posts: the row `say` writes is what the agreement reads.
    fn agree(&self, mut args: Vec<String>) -> R<Answer> {
        let explicit_project = take_foreign_target(&mut args, &self.via)?;
        let (bar, falsifiers, findings, nxt) = (flag(&mut args, "--bar"), flag(&mut args, "--falsifiers"), flag(&mut args, "--findings"), flag(&mut args, "--next"));
        let author = switch(&mut args, "--author");
        let (room_name, epoch) = match args.first() {
            Some(a) => room_ref(a, &self.via)?,
            None => ("ROOM".to_string(), None),
        };
        let room = if args.is_empty() { Room::of(Vec::new()) } else { Room::read(self.store, &room_name)? };
        let reviewers = room.reviewers(epoch.or_else(|| room.seat_epoch(&self.seat)));
        let nxt = nxt.or_else(|| (args.len() == 2).then(|| meldblock::room_next(&reviewers, &args[1])));
        if args.len() != 2 {
            return Err(self.refuse("agree_usage", &[kv("agree", self.ready_line(&room_name, epoch, args.get(1).map(String::as_str), author))]));
        }
        let tip = args[1].clone();
        let submit = if author { format!("{SUBMIT} {tip} ") } else { String::new() };
        let line = if bar.is_some() || falsifiers.is_some() || findings.is_some() {
            let (Some(bar), Some(falsifiers), Some(findings), Some(nxt)) = (bar, falsifiers, findings, nxt) else {
                return Err(self.refuse("agree_usage", &[kv("agree", self.ready_line(&room_name, epoch, Some(&tip), author))]));
            };
            format!("{submit}MELD OUTCOME: AGREED | BAR: {bar} | FALSIFIERS: {falsifiers} | FINDINGS: {findings} | TIP: {tip} | NEXT: {nxt}")
        } else {
            if !standing::is_standing_room(&room_name) {
                self.stale_run_refusal(&room_name, &room, epoch, "DONE")?;
            }
            let at = epoch.or_else(|| room.seat_epoch(&self.seat)).or_else(|| room.seed(None, false).0);
            submit + &self.countersign(&room, at, &tip, &room_name, &reviewers, author)?
        };
        if let (None, Some(why)) = meldblock::parse_outcome(&line) {
            // No line when neither the room nor the caller names a commit: it would be refused again.
            let ready = self.ready_line(&room_name, epoch, Some(&tip), author);
            let ready = if ready.contains(" SHA ") { String::new() } else { format!("\n  paste this line with your finding in it:\n  {ready}") };
            return Err(self.refuse("agree_bad", &[kv("why", why), kv("agree", ready)]));
        }
        let mut out = if standing::is_standing_room(&room_name) { self.standing_say(&room_name, &line, "DONE", None, None)? } else { self.say_in_project(&args[0], "DONE", &line, explicit_project.as_deref(), None)? };
        let (stale, _) = self.stale_lines(Some(&tip));
        if !stale.is_empty() {
            let last = out.lines.pop();
            out.lines.extend(stale);
            out.lines.extend(last);
        }
        Ok(out)
    }

    /// `_countersign`: a bare `agree ROOM TIP` joins the AGREED another seat's DONE already stands on, in that close's words.
    fn countersign(&self, room: &Room, epoch: Option<i64>, tip: &str, room_name: &str, reviewers: &[String], author: bool) -> R<String> {
        let want = meldblock::outcome_tip(Some(tip));
        let me = cf(&self.seat);
        let last = closes(room, epoch);
        let standing: Vec<&meldblock::Outcome> = last
            .iter()
            .filter(|(seat, _)| **seat != me)
            .filter_map(|(_, (_, _, b))| b.as_ref())
            .filter(|b| b.get("outcome").map(String::as_str) == Some("AGREED"))
            .collect();
        if let Some(b) = standing.iter().rev().find(|b| b.get("tip") == want.as_ref()) {
            let get = |k: &str| b.get(k).cloned().unwrap_or_default();
            if get("falsifiers").is_empty() {
                return Ok(format!("AGREED {tip}"));
            }
            if !author {
                return Err(self.refuse("agree_no_reading", &[kv("tip", tip), kv("agree", self.ready_line(room_name, epoch, Some(tip), author))]));
            }
            let next = b.get("next").filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| meldblock::room_next(reviewers, tip));
            return Ok(format!("MELD OUTCOME: AGREED | BAR: {} | FALSIFIERS: {} | FINDINGS: {} | TIP: {tip} | NEXT: {next}", get("bar"), get("falsifiers"), get("findings")));
        }
        if !standing.is_empty() {
            let tips: BTreeSet<String> = standing.iter().filter_map(|b| b.get("tip").cloned()).collect();
            return Err(self.refuse("agree_other_tip", &[kv("room", room_name), kv("tip", tip), kv("standing", tips.into_iter().collect::<Vec<_>>().join(", ")),
                                                         kv("agree", self.ready_line(room_name, epoch, Some(tip), author))]));
        }
        Ok(format!("AGREED {tip}"))
    }

    /// `_status_lines`: one line per meld room this seat read inside the status window.
    fn status_lines(&self) -> Vec<String> {
        let suffix = format!(".meldread.{}.json", seat_key(&self.seat));
        let window = STATUS_WINDOW_H * 3600;
        let rooms: BTreeSet<String> = std::fs::read_dir(&self.store.chat_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(&suffix))
            .filter_map(|e| read_json(&e.path())?.get("room")?.as_str().map(str::to_string))
            .filter(|room| !room.is_empty() && is_meld_room(room) && moved_within(self.store, room, window))
            .collect();
        let mut out = Vec::new();
        for room_name in rooms {
            let Ok(room) = Room::read(self.store, &room_name) else { continue };
            let Some(epoch) = room.seat_epoch(&self.seat) else { continue };
            let st = self.state(&room, epoch, room.rows.len());
            let life = self.life(&room_name, &room, &st);
            let peer = if st.role == "joiner" { st.convener.clone().unwrap_or_default() } else { st.invited.first().cloned().unwrap_or_else(|| "?".into()) };
            let why = if life.why.is_empty() { String::new() } else { format!(" ({})", life.why) };
            out.push(t("status_row", &[kv("room", &room_name), kv("role", st.role), kv("status", if self.reopened(&room_name, &room, &st).is_empty() { status(&st) } else { "reopened" }), kv("state", &life.state), kv("why", why), kv("peer", safe(&peer))]));
        }
        out
    }
}

// --------------------------------------------------------------------------------------------- the melds a seat owes

/// A meld whose next move is the seat's: the room, why (the meeting's own words, or the take it has not posted), and how
/// many minutes it has waited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwedMeld {
    pub room: String,
    pub why: String,
    pub waited_m: i64,
}

/// `meld._seed_norms`: a seed's own norms, the team's where it stamps none.
fn seed_norms(seed: &str, settings: &crate::settings::Settings) -> meeting::Norms {
    let fallback = if meeting::norms_search(seed).is_some() { meeting::Norms::default() } else { team_norms(settings) };
    meeting::read_norms(seed, &fallback)
}

fn team_norms(settings: &crate::settings::Settings) -> meeting::Norms {
    meeting::Norms {
        style: Some(settings.text(meeting::STYLE)),
        stall_m: Some(settings.int(meeting::STALL)),
        abandon_h: Some(meeting::ABANDON_AFTER_H),
        quote: Some(meeting::QUOTE_RULE),
        ..meeting::Norms::default()
    }
}

/// What `owed_melds` and `meeting_ended` read of one room for `seat`: the room, the epoch, its parties and seed,
/// the epoch's spoken rows, and the meeting lifecycle `status` reads.
struct SeatMeeting {
    room: Arc<Room>,
    epoch: i64,
    parties: Vec<String>,
    seed: String,
    spoken: Vec<meeting::Spoken>,
    life: meeting::Life,
}

/// `owed_melds`' per-room read for one room: the epoch `seat_epoch`/the newest inviting seed names (or `epoch`,
/// the round an invite stamped), the parties and seed at it, and `meeting::lifecycle`'s answer — the read
/// `fleet chat meld status` makes. None when the room does not read, holds no epoch for `seat`, or `seat` is no
/// party of it: a caller keeps its reminder on None.
fn seat_meeting(store: &ChatStore, team: &meeting::Norms, seat: &str, room_name: &str, epoch: Option<i64>, now: i64) -> Option<SeatMeeting> {
    let cached = load_cached_meld_room(store, room_name)?;
    let epoch = epoch.or_else(|| {
        cached.seat_epochs.get(seat).copied().or_else(|| {
            let (e, _, seed) = &cached.newest_seed;
            seed.as_deref().filter(|s| invited(s).iter().any(|i| i == seat)).and(*e)
        })
    })?;
    let room = if let Some(sub) = cached.epochs.get(&epoch) {
        Arc::clone(sub)
    } else if !cached.present_epochs.contains(&epoch) {
        return None;
    } else if let Some(sub) = cached.get_extra_epoch(epoch) {
        sub
    } else {
        let full = Room::read_unheld(store, room_name).ok()?;
        let sub = Arc::new(full.during(epoch));
        cached.insert_extra_epoch(meld_room_cache(), epoch, Arc::clone(&sub));
        sub
    };
    let (_, convener, seed) = room.seed(Some(epoch), true);
    let seed = seed.unwrap_or_default();
    let left = left_seats(&room, epoch);
    let parties: Vec<String> = convener.into_iter().chain(invited(&seed)).filter(|p| !left.contains_key(p)).collect();
    if !parties.iter().any(|p| p == seat) {
        return None;
    }
    let spoken: Vec<meeting::Spoken> = room
        .rows
        .iter()
        .zip(&room.said)
        .filter_map(|(m, s)| {
            let s = s.as_ref().filter(|s| s.epoch == Some(epoch))?;
            let at = meeting::row_time(m.get("ts").and_then(Value::as_str));
            Some(meeting::Spoken { from: s.from.clone(), text: s.text.clone(), at, marker: s.marker.map(str::to_string), ready: s.ready.map(i128::from) })
        })
        .collect();
    let fallback = if meeting::norms_search(&seed).is_some() { meeting::Norms::default() } else { team.clone() };
    let norms = meeting::read_norms(&seed, &fallback);
    let record = agreement::room_record_with(store, &store.global_dir, &agreement::TargetContext::default(), room_name).ok();
    let life = meeting::lifecycle(&spoken, &parties, now, &norms, record.as_ref());
    Some(SeatMeeting { room, epoch, parties, seed, spoken, life })
}

/// The (epoch, room) an invite row's `[MELD-INVITE e:N] room=X` stamp names — the meeting the invite points at,
/// read loose (an ask's kept text may be clipped before the row's tail). None when the stamp is not there.
pub fn invite_ref(text: &str) -> Option<(i64, String)> {
    let at = text.find("[MELD-INVITE e:")?;
    let rest = &text[at + "[MELD-INVITE e:".len()..];
    let (e, end) = digits_at(rest, 0)?;
    let rest = rest[end..].strip_prefix("] room=")?;
    let room_end = rest.find(py_space).unwrap_or(rest.len());
    let room = &rest[..room_end];
    (!room.is_empty()).then(|| (e, room.to_string()))
}

/// Whether the meeting an invite named has ended for `seat`: the terminal lifecycle states `owed_melds` owes
/// nothing on (agreed, abandoned, closed), or one whose door would refuse a party's next row ([`ended`]) — the read `fleet chat meld
/// status` makes (`seat_meeting`). `epoch` pins the round the invite stamped; None reads the epoch
/// `owed_melds` would. Some(false) is a live meeting; None is a room, epoch or seat part that cannot be read —
/// the caller keeps its reminder either way (fail-safe toward reminding).
pub fn meeting_ended(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, room: &str, epoch: Option<i64>, now: i64) -> Option<bool> {
    let m = seat_meeting(store, &team_norms(settings), seat, room, epoch, now)?;
    Some(matches!(m.life.state.as_str(), "agreed" | "abandoned" | "closed") || ended(store, &m.room, m.epoch))
}

/// The melds that wait on `seat`, over the rooms `fleet chat meld status` lists for it (each it read inside
/// `meld.owed_turn_window_h`), each judged by the meeting lifecycle `status` reads (`Door::life`), read with no
/// poster: a stalled meeting whose owed seats name it, or a converge meld where another party posted its take, this
/// seat posted none, and the problem has stood `take_after_s`. An agreed or abandoned meeting owes nothing, nor one
/// whose door would refuse a party's next row. The refocus line's "melds waiting on you" (fleetd-hooks
/// facts/owed_by.rs) reads it.
pub fn owed_melds(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, take_after_s: i64, now: i64) -> (Vec<OwedMeld>, Vec<String>) {
    let suffix = format!(".meldread.{}.json", seat_key(seat));
    let window = STATUS_WINDOW_H * 3600;
    let mut faults = Vec::new();
    let rooms: BTreeSet<String> = std::fs::read_dir(&store.chat_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(&suffix))
        .filter_map(|e| match read_json_room(&e.path()) {
            Ok(Some(room)) => Some(room),
            Ok(None) => None,
            Err(why) => {
                faults.push(format!("meld record {} did not read: {why}", e.file_name().to_string_lossy()));
                None
            }
        })
        .filter(|room| !room.is_empty() && is_meld_room(room) && moved_within(store, room, window))
        .collect();
    let team = team_norms(settings);
    let mut out = Vec::new();
    for room_name in rooms {
        let Some(m) = seat_meeting(store, &team, seat, &room_name, None, now) else { continue };
        if matches!(m.life.state.as_str(), "agreed" | "abandoned" | "closed") {
            continue;
        }
        // Asked only for a meeting about to be named: it walks the room's rows.
        let ended = || ended(store, &m.room, m.epoch);
        // a take is a marked row that is not the problem statement (a seed row carries the convener's [HOLD] too)
        let took = |p: &str| m.spoken.iter().any(|s| s.from == p && s.marker.is_some() && seed_stamp(&s.text).is_none());
        let first = m.spoken.iter().filter_map(|s| s.at).min();
        let posted: Vec<&String> = m.parties.iter().filter(|p| *p != seat && took(p)).collect();
        // A missing take is named before the stall's own reason, with the wait counted from the meeting's start.
        if let Some(first) = first.filter(|f| converge::is_converge(&m.seed) && !took(seat) && !posted.is_empty() && now - f >= take_after_s && !ended()) {
            let names: Vec<&str> = posted.iter().map(|p| p.as_str()).collect();
            out.push(OwedMeld { room: room_name, why: format!("{} posted a take; yours is not in", names.join(", ")), waited_m: (now - first).div_euclid(60) });
        } else if m.life.owed.iter().any(|s| s == seat) && !ended() {
            out.push(OwedMeld { room: room_name, why: m.life.why, waited_m: m.life.idle_m });
        }
    }
    (out, faults)
}

pub(super) fn review_of(store: &ChatStore, room: &str) -> std::io::Result<Option<(String, String)>> {
    if slug(room) != room || !(is_minted(room) || is_pair(room)) { return Ok(None); }
    let got = read_checked(store, room);
    if got.fault.is_some() || got.identity.is_none() { return Err(std::io::ErrorKind::InvalidData.into()); }
    let (_, author, seed) = Room::of(got.rows.clone()).seed(None, false);
    let tip = seed.and_then(|s| meeting::read_norms(&s, &meeting::Norms::default()).tip);
    Ok(author.zip(tip))
}

pub(super) fn conveners_of_tip(store: &ChatStore, _settings: &crate::settings::Settings, tip: &str) -> std::io::Result<BTreeSet<String>> {
    let window = STATUS_WINDOW_H.saturating_mul(3600);
    let mut authors = BTreeSet::new();
    for room in crate::readop::rooms(store, false)? {
        if !(is_minted(&room) || is_pair(&room)) { continue; }
        let moved = std::fs::symlink_metadata(store.room_path(&room))?.modified()?;
        if moved.elapsed().unwrap_or_default().as_secs() as i64 > window { continue; }
        if let Some((seat, found)) = review_of(store, &room)? {
            if found == tip { authors.insert(seat); }
        }
    }
    Ok(authors)
}

/// `_recent` without a door: a room that moved inside the status window.
fn moved_within(store: &ChatStore, room: &str, window: i64) -> bool {
    let moved = std::fs::symlink_metadata(store.room_path(room)).ok().filter(|m| m.file_type().is_file()).and_then(|m| m.modified().ok());
    let age = moved.and_then(|m| std::time::SystemTime::now().duration_since(m).ok()).map_or(i64::MAX, |d| d.as_secs() as i64);
    moved.is_some() && age <= window
}

// --------------------------------------------------------------------------------------------- the block a close owes

/// `block_of`: what a row owes the agreement record when it holds an outcome on a commit. The seat's own process adds the
/// tree and says it (`meld.block`) BEFORE the row posts. `pending`: the rows this call is about to post, read as if in the room.
pub fn block_of(store: &ChatStore, row: &Map<String, Value>, room: &str, pending: &[Map<String, Value>]) -> Option<Value> {
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    if row.get("foreign").is_some_and(|f| !f.is_null()) {
        return None;
    }
    let parsed = meldblock::parse_outcome(text).0?;
    if !matches!(parsed.get("outcome").map(String::as_str), Some("AGREED" | "SPLIT")) {
        return None;
    }
    let tip = meldblock::code_tip(parsed.get("tip").map(String::as_str))?;
    let block = match meldblock::outcome_headers(text).next() {
        Some(at) => text[at..].split('\n').next().unwrap_or("").to_string(),
        None => format!("{} {tip}", parsed.get("outcome").map(String::as_str).unwrap_or("AGREED")),
    };
    let seat = row.get("from").and_then(Value::as_str).unwrap_or("");
    let got = read_checked(store, room);
    let rows: Vec<Row> = if got.fault.is_none() { got.rows.clone() } else { Vec::new() };
    let wrote = got.fault.is_none()
        && rows.iter().chain(pending).any(|m| {
            let t = m.get("text").map(crate::render::py_str).unwrap_or_default();
            m.get("from").and_then(Value::as_str) == Some(seat) && t.contains(SUBMIT) && t.contains(&tip)
        });
    let reviewers = Room::of(rows).reviewers(None);
    Some(json!({"room": room, "tip": tip, "block": block, "author": wrote,
                "key": format!("block:{seat}:{}", row.get("id").map(crate::render::py_str).unwrap_or_default()),
                "agree": meldblock::agree_command(room, &tip, true, &reviewers), "unheard": unheard_line(room, &tip, &reviewers)}))
}

/// `unheard`: the one line a close the agreement record has not heard prints, here and in the client that could not tell it.
pub fn unheard(store: &ChatStore, room: &str, tip: &str) -> String {
    let got = read_checked(store, room);
    let reviewers = if got.fault.is_none() { Room::of(got.rows.clone()).reviewers(None) } else { Vec::new() };
    unheard_line(room, tip, &reviewers)
}

fn unheard_line(room: &str, tip: &str, reviewers: &[String]) -> String {
    t("not_heard", &[kv("room", room), kv("tip", tip), kv("agree", meldblock::agree_command(room, tip, true, reviewers))])
}

pub fn heard_first_in(store: &ChatStore, project_id: Option<&str>, seat: &str, row: &Value, room: &str) -> Option<String> {
    let block = block_of(store, row.as_object()?, room, std::slice::from_ref(row.as_object()?))?;
    let text = block.get("block").and_then(Value::as_str).unwrap_or("");
    let tip = block.get("tip").and_then(Value::as_str).unwrap_or("");
    match agreement::heard_in(store, project_id, seat, room, text) {
        Ok(true) => None,
        Ok(false) => Some(unheard(store, room, tip)),
        Err(e) => Some(format!("fleet chat: fleetd could not read its agreement record ({e}); nothing was posted")),
    }
}

// ------------------------------------------------------------------------------------------------------------- answer

/// How a verb reads the words past its names: `Names`, it has no text; `Topic`, they are a topic, a question or a line, and a
/// flag-shaped word among them is a flag until `--`; `Body(n)`, after n positionals they are the message, free text.
#[derive(Clone, Copy)]
pub enum Text {
    Names,
    Topic,
    Body(usize),
}

/// One meld verb and the flags it reads past the ones every verb takes: (verb, switches, valued, its text, rest).
pub type VerbFlags = (&'static str, &'static [&'static str], &'static [&'static str], Text, &'static [&'static str]);

/// The one table the door refuses an unknown flag by.
pub const VERB_FLAGS: [VerbFlags; 14] = [
    ("standing", &[], &[], Text::Topic, &["--say"]),
    ("pull", &[], &[], Text::Topic, &[]),
    ("advise", &[], &["--class", "--hold-class"], Text::Topic, &[]),
    ("invite", &["--threshold", "--question", "--converge", "--no-converge", "--blind", "--kind coordinate"], &["--into", "--ring", "--tip", "--topic", "--kind", "--blind-window", "--share"], Text::Topic, &[]),
    ("say", &[crate::rowask::FLAG], &["--marker", "--class", "--hold-class", "--hold-why", "--until", "--project", "--fabd-repo"], Text::Body(1), &[]),
    ("join", &[], &[], Text::Names, &[]),
    ("leave", &[], &[], Text::Names, &[]),
    ("status", &["--json"], &[], Text::Names, &[]),
    ("recv", &[], &["--timeout"], Text::Names, &[]),
    ("contests", &["--json"], &["--hours", "--topic", "--family"], Text::Names, &[]),
    ("pack", &["--print"], &["--round", "--winner", "--repo"], Text::Names, &[]),
    ("cases", &["--json", "--build"], &["--file", "--project", "--part", "--place", "--at", "--refuse", "--why"], Text::Names, &[]),
    ("agree", &["--author"], &["--bar", "--falsifiers", "--findings", "--next", "--project", "--fabd-repo"], Text::Names, &[]),
    ("help", &[], &["--lane", "--decision", "--option", "--read", "--turns"], Text::Names, &[]),
];

/// One `chat.meld` request, as the door reads it.
pub struct Request<'a> {
    pub via: &'a str,
    pub args: Vec<String>,
    pub body: Option<&'a str>,
    pub client: Value,
    pub session: Option<String>,
}

/// Prepared blind converge meld invite for a machine opener (`auto-meld`).
pub struct ConvergeInvite {
    pub room: String,
    pub epoch: Option<i64>,
    pub posts: Vec<Map<String, Value>>,
}

pub fn seed_epoch(rows: &[Map<String, Value>]) -> Option<i64> {
    Room::of(rows.to_vec()).seed(None, true).0
}

pub fn invite_converge_blind(
    store: &ChatStore,
    settings: &crate::settings::Settings,
    peers: &str,
    topic: &str,
    sender: &str,
    room: &str,
) -> Result<ConvergeInvite, String> {
    let wake = crate::wait::WakePlane::new();
    let poster = Poster::new(
        store,
        settings,
        &wake,
        crate::postop::Caller {
            name: sender.to_string(),
            public_key_hex: String::new(),
            principal_id: None,
            project_id: None,
        },
    );
    let review = |_: &str, _: &[String]| BTreeMap::new();
    let door = Door {
        store,
        poster: &poster,
        seat: sender.to_string(),
        via: "meld".to_string(),
        client: json!({"family": "fleetd", "model": "fleetd"}),
        session: None,
        review: &review,
    };
    let (invited_room, out) = door
        .invite(peers, topic, Some(room), None, None, None, true, true, None, None, false, None)
        .map_err(|r| r.text)?;
    let post_rows: Vec<Map<String, Value>> = out
        .posts
        .iter()
        .filter_map(|p| p.get("row").and_then(Value::as_object).cloned())
        .collect();
    let epoch = seed_epoch(&post_rows);
    Ok(ConvergeInvite { room: invited_room, epoch, posts: out.posts })
}

/// `answer`: one `fleet chat meld` call.
pub fn answer(store: &ChatStore, poster: &Poster<'_>, req: Request<'_>, review: Review<'_>) -> PyJson {
    let door = Door { store, poster, seat: poster.me.name.clone(), via: req.via.to_string(), client: req.client, session: req.session, review };
    let mut got = door.verb(req.args, req.body).unwrap_or_else(|r| Answer { notes: vec![r.text], rc: r.rc, ..Answer::default() });
    let read = got.read.take();
    let pending: Vec<Map<String, Value>> = got.posts.iter().filter_map(|p| p.get("row").and_then(Value::as_object).cloned()).collect();
    let posts: Vec<Value> = got
        .posts
        .into_iter()
        .map(|mut p| {
            let room = p.get("room").and_then(Value::as_str).unwrap_or("").to_string();
            let block = p.get("row").and_then(Value::as_object).and_then(|row| block_of(store, row, &room, &pending));
            p.insert("block".into(), block.unwrap_or(Value::Null));
            Value::Object(p)
        })
        .collect();
    // _show_owed: every meld call that read a room ends by printing first what the seat is still owed among the rows it passed,
    // within what its own lines leave of one whole read, and builds the one receipt from everything printed, in print order.
    let receipts = match read {
        None => Vec::new(),
        Some((room, rows, upto, seen)) => {
            let said = got.lines.iter().chain(&got.notes).map(|x| crate::render::size(x)).fold((0, 0), |a, s| (a.0 + s.0 as i64, a.1 + s.1 as i64));
            let left = (crate::render::FULL_BYTES as i64 - said.0, crate::render::FULL_LINES as i64 - said.1);
            let claimed: BTreeSet<usize> = seen.iter().map(|(i, _)| *i).collect();
            let (again, shown) = door.again(&room, &rows, upto, &claimed, left);
            got.lines = again.into_iter().chain(std::mem::take(&mut got.lines)).collect();
            receipts(&room, &rows, &shown.into_iter().chain(seen).collect::<Vec<_>>())
        }
    };
    let texts = |items: &[String]| PyJson::Array(items.iter().map(|s| PyJson::str(s)).collect());
    let mut out = PyJson::obj([
        ("lines", texts(&got.lines)),
        ("notes", texts(&got.notes)),
        ("rc", PyJson::int(got.rc)),
        ("posts", PyJson::Array(posts.iter().map(PyJson::from).collect())),
        ("recv_after", got.recv_after.map_or(PyJson::Null, |room| PyJson::obj([("room", PyJson::str(&room))]))),
        ("receipts", PyJson::Array(receipts.iter().map(PyJson::from).collect())),
    ]);
    for (key, value) in got.extra {
        out.set(&key, value);
    }
    out
}

impl Door<'_> {
    /// `_verb`: the dispatch.
    fn verb(&self, words: Vec<String>, body: Option<&str>) -> R<Answer> {
        let mut args = words;
        if let Some(named) = flag(&mut args, "--seat").filter(|n| !n.is_empty()) {
            if !crate::names::recipient_matches(&named, &self.seat) {
                return Err(refused(t("wrong_seat", &[kv("named", safe(&named)), kv("seat", &self.seat)])));
            }
        }
        let room_flag = flag(&mut args, "--room");
        let wait = switch(&mut args, "--wait");
        let verb = args.first().cloned().unwrap_or_else(|| "status".into());
        if wait && verb != "invite" {
            return Err(refused(format!("fleet chat {via} {verb}: --wait is only {q}invite{q}'s (it arms the room waiter after an invite); {verb} does not wait. To park on a room: fleet chat wait --seat SEAT --room ROOM", via = self.via, q = '\u{60}')));
        }
        if let Some(room) = room_flag.filter(|_| matches!(verb.as_str(), "say" | "recv" | "join" | "leave" | "agree" | "advise" | "pull" | "status" | "cases")) {
            if args.get(1) != Some(&room) {
                args.insert(1, room);
            }
        }
        if args.iter().take(2).any(|a| a == "-h" || a == "--help") {
            return Ok(said_lines(vec![usage(&self.via)]));
        }
        let Some((_, switches, valued, text, rest)) = VERB_FLAGS.iter().find(|row| row.0 == verb).copied() else {
            return Ok(Answer { notes: vec![usage(&self.via)], rc: 2, ..Answer::default() });
        };
        let known: Vec<&str> = switches.iter().chain(EVERY_VERB.iter()).copied().collect();
        let text_at = match text { Text::Body(at) => Some(at), Text::Topic | Text::Names => None };
        if let Some(refusal) = fleetd_infra::argv::unknown_flag(&format!("fleet chat {} {verb}", self.via), args.get(1..).unwrap_or(&[]), &known, valued, text_at, rest) {
            return Err(refused(if matches!(text, Text::Topic) { refusal + "; a flag-shaped word meant as text goes after `--`" } else { refusal }));
        }
        let text_start: Option<usize> = match text {
            Text::Names => None,
            Text::Body(at) => Some(at + 1),
            Text::Topic => Some(match verb.as_str() { "invite" => self.invite_topic_at(&args), "pull" => 3, _ => 2 }),
        };
        if help_asked(&args, text_start, valued) {
            return Ok(said_lines(vec![usage(&self.via)]));
        }
        self.poster.touch_seen(&self.seat);
        let standing_room = args.get(1).is_some_and(|r| standing::is_standing_room(r));
        if verb == "standing" {
            return if args.len() >= 2 { self.standing(&args[1..], body) } else { Ok(Answer { lines: vec![usage(&self.via)], notes: vec![t("standing_usage", &[kv("via", &self.via)])], rc: 2, ..Answer::default() }) };
        }
        if verb == "pull" && args.len() >= 3 {
            return self.pull(&args[1], &args[2], &text_of(&args[3..]));
        }
        if verb == "invite" && ahead(&args).iter().position(|a| a == "--into").and_then(|i| args.get(i + 1)).is_some_and(|r| standing::is_standing_room(r)) {
            if ahead(&args).iter().any(|a| a == "--share") {
                return Err(self.refuse("share_standing", &[]));
            }
            if ahead(&args).iter().any(|a| a == "--kind") {
                return Err(self.refuse("kind_standing", &[kv("kind", coordinate::KIND)]));
            }
            if ahead(&args).iter().any(|a| a == "--converge" || a == "--blind" || a == "--blind-window") {
                return Err(self.refuse("converge_standing", &[]));
            }
            let into = flag(&mut args, "--into").unwrap_or_default();
            let mut peers = Vec::new();
            for peer in args.get(1).map(|p| p.replace(',', " ")).unwrap_or_default().split_whitespace() {
                peers.push(self.invitee(peer, "invite")?);
            }
            let mut out = Answer::default();
            for peer in peers {
                let one = self.add(&into, &peer)?;
                out.lines.extend(one.lines);
                out.posts.extend(one.posts);
            }
            return Ok(out);
        }
        if standing_room && matches!(verb.as_str(), "leave" | "join" | "recv") {
            return match verb.as_str() {
                "leave" => self.leave(&args[1]),
                "join" => self.standing_join(&args[1]),
                _ => self.standing_recv(&args[1]),
            };
        }
        // `leave` works on ANY meld room the seat joined, not only a standing room: a seat invited to a converge (or
        // pair) meld steps out of it and is woken by it no more. The standing-room leave above stays as it was.
        if verb == "leave" && args.len() >= 2 {
            return self.meld_leave(&args[1]);
        }
        match verb.as_str() {
            "invite" if args.len() >= 3 => self.invite_verb(args, wait),
            "join" if args.len() >= 2 => self.join(&args[1]),
            "recv" if args.len() >= 2 => {
                flag(&mut args, "--timeout");
                match args.get(1) {
                    Some(room) => self.recv(room),
                    None => Ok(Answer { notes: vec![usage(&self.via)], rc: 2, ..Answer::default() }),
                }
            }
            "say" if args.len() >= 2 => {
                let explicit_project = take_foreign_target(&mut args, &self.via)?;
                let marker = flag(&mut args, "--marker");
                let hold_cls = self.hold_class_flag(&mut args)?;
                if hold_cls.is_some() && marker.as_deref().unwrap_or("").to_uppercase() != "HOLD" {
                    return Err(self.refuse("hold_class_marker", &[kv("what", format!("--marker {}", marker.as_deref().unwrap_or("none"))), kv("want", "--marker HOLD")]));
                }
                let hold_why = crate::postop::take_hold_why(&mut args, &format!("{} say", self.via))?;
                let hours = self.until_flags(&mut args)?;
                // `--again` is the word chat.row_ask's refusal names; it stands before the room, after the room, or last (never past `--`).
                if args.get(1).map(String::as_str) == Some(crate::rowask::FLAG) {
                    args.remove(1);
                } else if args.get(2).map(String::as_str) != Some("--") {
                    if let Some(i) = (2..args.len()).find(|&i| args[i] == crate::rowask::FLAG && (i == 2 || i + 1 == args.len())) {
                        args.remove(i);
                    }
                }
                if args.len() < 2 {
                    return Ok(Answer { notes: vec![usage(&self.via)], rc: 2, ..Answer::default() });
                }
                crate::postop::refuse_leading_words(&mut args, 2, &["--marker", "--seat", "--class", "--hold-class", "--hold-why", "--until", "--project", "--fabd-repo", crate::rowask::FLAG], &format!("{} say", self.via), "<room> [--marker M] [--class C] [--hold-why REASON] <text...>")?;
                let mut text = crate::postop::one_body(args[2..].join(" "), body, &format!("{} say", self.via), None, false)?;
                if let Some(cls) = hold_cls {
                    text = crate::holdclass::format_hold_text(&text, cls).map_err(|why| refused(format!("fleet chat {}: {why}", self.via)))?;
                }
                let marker = marker.unwrap_or_default();
                let standing_room = standing::is_standing_room(&args[1]);
                if standing_room && !hours.is_empty() {
                    return Err(self.refuse("until_standing", &[]));
                }
                let mut said = if standing_room { self.standing_say(&args[1], &text, &marker, None, hold_why)? } else { self.say_in_project(&args[1], &marker, &text, explicit_project.as_deref(), hold_why)? };
                self.hold_until(&mut said, &hours)?;
                door_notes(said)
            }
            "agree" => self.agree(args[1..].to_vec()),
            "status" => {
                if switch(&mut args, "--json") {
                    let [_, room] = args.as_slice() else {
                        return Err(refused(format!("fleet chat {}: status --json reads one room: status ROOM --json", self.via)));
                    };
                    return self.verdict(room);
                }
                let lines = self.status_lines();
                Ok(said_lines(if lines.is_empty() { vec![t("no_melds", &[kv("via", &self.via), kv("seat", &self.seat)])] } else { lines }))
            }
            "contests" => self.contests(args),
            "pack" => self.pack(args),
            "cases" => self.cases_verb(args),
            "help" => self.help(args[1..].to_vec()),
            "advise" => self.advise(args[1..].to_vec(), body),
            _ => Ok(Answer { notes: vec![usage(&self.via)], rc: 2, ..Answer::default() }),
        }
    }

    /// Each `--until HOUR` of a say, as the instants the stall watch reads (stallwake.rs).
    fn until_flags(&self, args: &mut Vec<String>) -> R<Vec<i64>> {
        let zone = crate::askdue::zone(self.poster.settings);
        let mut hours = Vec::new();
        while ahead(args).iter().any(|a| a == "--until") {
            let raw = flag(args, "--until").unwrap_or_default();
            let at = crate::askdue::hour_at(&raw, crate::readop::now_epoch(), &zone)
                .ok_or_else(|| self.refuse("until_bad", &[kv("got", crate::render::py_repr(&json!(raw)))]))?;
            hours.push(at);
        }
        Ok(hours)
    }

    /// The say's rows carry the hours the meeting goes on at, under their signature, and the answer says so.
    fn hold_until(&self, said: &mut Answer, hours: &[i64]) -> R<()> {
        let Some(next) = hours.iter().copied().min() else { return Ok(()) };
        for post in &mut said.posts {
            let Some(row) = post.get_mut("row").and_then(Value::as_object_mut) else { continue };
            row.insert(stallwake::UNTIL.into(), json!(hours));
            let sign = crate::store::canonical_row_bytes(&Value::Object(row.clone())).map_err(|e| refused(format!("chat.post: {e}")))?;
            post.insert("sign_hex".into(), json!(fleetd_infra::crypto::hex_encode(&sign)));
        }
        let now = crate::readop::now_epoch();
        let next = next.min(now + stallwake::HELD_MOST_S);
        let clock = crate::ownerclock::OwnerClock::at(crate::askdue::zone(self.poster.settings), now);
        let hour = fleetd_infra::time::epoch_ts(next);
        let hour = clock.when(&hour).unwrap_or(hour);
        said.lines.insert(said.lines.len().saturating_sub(1), t("said_until", &[kv("hour", hour)]));
        Ok(())
    }

    fn invite_verb(&self, mut args: Vec<String>, wait: bool) -> R<Answer> {
        let (into, ring, tip, share_raw) = (flag(&mut args, "--into"), flag(&mut args, "--ring"), flag(&mut args, "--tip"), flag(&mut args, "--share"));
        let share = match share_raw {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                let ok = !trimmed.is_empty()
                    && trimmed.len() <= 64
                    && !trimmed.starts_with('-')
                    && !trimmed.starts_with(crate::store::DM_PREFIX)
                    && trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
                if !ok {
                    return Err(self.refuse("share_bad", &[kv("got", crate::render::py_repr(&json!(raw)))]));
                }
                if into.as_deref().is_some_and(is_pair) {
                    return Err(self.refuse("share_pair", &[]));
                }
                Some(slug(trimmed))
            }
        };
        let has_blind_window = ahead(&args).iter().any(|a| a == "--blind-window");
        let blind_window_raw = flag(&mut args, "--blind-window");
        let blind_window = if has_blind_window {
            let raw = blind_window_raw.as_deref().unwrap_or("");
            let secs = converge::parse_blind_window(raw)
                .ok_or_else(|| self.refuse("blind_window_bad", &[kv("got", crate::render::py_repr(&json!(raw)))]))?;
            Some(secs)
        } else {
            None
        };
        let blind = switch(&mut args, "--blind") || blind_window.is_some();
        let explicit = switch(&mut args, "--converge");
        let no_converge = switch(&mut args, "--no-converge");
        let kind = flag(&mut args, "--kind");
        let coordinate = match kind.as_deref() {
            None => false,
            Some(k) if k == coordinate::KIND => true,
            Some(other) => return Err(self.refuse("kind_unknown", &[kv("kind", other), kv("kinds", coordinate::KIND)])),
        };
        if coordinate && (explicit || no_converge || blind) {
            return Err(self.refuse("kind_converge_conflict", &[kv("kind", coordinate::KIND)]));
        }
        if coordinate && tip.is_some() {
            return Err(self.refuse("kind_no_tip", &[kv("kind", coordinate::KIND)]));
        }
        let converging = !coordinate && (!no_converge || explicit);
        if converging && no_converge {
            return Err(self.refuse("converge_conflict", &[]));
        }
        if blind && !converging {
            return Err(self.refuse("blind_alone", &[]));
        }
        if let Some(tip) = tip.as_deref().filter(|t| !fleetd_infra::crypto::is_lower_hex(t, 40)) {
            return Err(self.refuse("bad_tip", &[kv("tip", crate::render::py_repr(&json!(tip)))]));
        }
        for f in ["--threshold", "--question"] {
            if ahead(&args).iter().any(|a| a == f) {
                return Err(self.refuse("council_flag", &[kv("flag", f), kv("via", &self.via)]));
            }
        }
        let topic_tag = flag(&mut args, "--topic");
        if topic_tag.as_deref().is_some_and(|t| !converge::TOPICS.contains(&t)) {
            return Err(self.refuse("contest_topic", &[kv("topics", converge::TOPICS.join(","))]));
        }
        if args.get(1).is_none() {
            return Ok(Answer { notes: vec![usage(&self.via)], rc: 2, ..Answer::default() });
        }
        // `args[1]` is the peer word as ever; every word after it is a peer too while it is an @word or a
        // bare word naming a roster seat or live alias, and the topic starts at the first word that is
        // neither (meld_invite_peers.rs: `invite PEER[,PEER...] TOPIC` written space-separated).
        let at = self.invite_topic_at(&args);
        let (room, mut out) = self.invite(&args[1..at].join(" "), &text_of(&args[at..]), into.as_deref(), ring.as_deref(), tip.as_deref(), None, converging, blind, blind_window, topic_tag.as_deref(), coordinate, share.as_deref())?;
        if wait {
            out.recv_after = Some(room);
        }
        Ok(out)
    }
}


/// Extract `share=<project>` from the seed row's own `NORMS:` section alone (never from free topic prose).
fn share_project(seed: &str) -> Option<String> {
    let head = seed.rsplit_once("| MELD DISCIPLINE:").map_or(seed, |(h, _)| h);
    let (_, after) = head.rsplit_once("| NORMS:")?;
    let norms = after.split(" | ").next().unwrap_or(after);
    norms.split_whitespace().find_map(|tok| {
        let proj = tok.strip_prefix("share=")?;
        let ok = !proj.is_empty()
            && proj.len() <= 64
            && !proj.starts_with('-')
            && !proj.starts_with(crate::store::DM_PREFIX)
            && proj.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        ok.then(|| slug(proj))
    })
}

/// Extract the meld's question from `[MELD e:<epoch>] PROBLEM: <topic> | convener=...`.
fn seed_question(seed: &str) -> Option<String> {
    let (_, after) = seed.split_once("] PROBLEM: ")?;
    let topic = after.rsplit_once(" | convener=").map_or(after, |(t, _)| t).trim();
    (!topic.is_empty()).then(|| topic.to_owned())
}

fn mirror_word(row: &Row, epoch: i64, is_seed: bool) -> Option<&'static str> {
    if row.get("foreign").is_some_and(|f| !f.is_null()) || crate::render::truthy(row.get("react")) {
        return None;
    }
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    let from = rows_text(row, "from");
    if text.is_empty() || from.is_empty() {
        return None;
    }
    if is_seed {
        return Some("in");
    }
    if converge::is_sealed(text, epoch) || converge::opens_sealed(text) {
        return None;
    }
    if converge::is_reveal(text, epoch) {
        return Some("says");
    }
    let said = parse(row)?;
    if said.epoch != Some(epoch) {
        return None;
    }
    if said.marker.is_none() && said.ready == Some(epoch) {
        return Some("in");
    }
    match said.marker {
        Some("YIELD" | "HOLD") => Some("says"),
        Some("DONE") => Some("agrees"),
        Some("ABORT") => Some("stops"),
        _ => None,
    }
}

/// Strip Fleet's leading `@seat ... [MELD e:N] ` prefix and trailing `[MARKER]` for shared-room prose.
fn clean_mirror_body(text: &str, is_seed: bool) -> String {
    if is_seed {
        if let Some(q) = seed_question(text) {
            return q;
        }
    }
    let mut t = text.trim_start_matches(py_space);
    while let Some(rest) = t.strip_prefix('@') {
        let end = rest.chars().take_while(|c| word_char(*c) || matches!(c, '.' | '-' | '_')).count();
        if end == 0 {
            break;
        }
        let after = &rest[end..];
        match after.strip_prefix(' ') {
            Some(next) => t = next.trim_start_matches(py_space),
            None => break,
        }
    }
    if let Some(after) = t.strip_prefix("[MELD e:") {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            if let Some(rest) = after[digits..].strip_prefix(']') {
                t = rest.trim_start_matches(py_space);
            }
        }
    }
    let mut end = t.trim_end_matches(py_space);
    for mk in MARKERS {
        let suffix = format!("[{mk}]");
        if let Some(prefix) = end.strip_suffix(&suffix) {
            end = prefix.trim_end_matches(py_space);
            break;
        }
    }
    if end.trim().is_empty() {
        text.trim().to_owned()
    } else {
        end.to_owned()
    }
}

pub fn mirror_row(store: &ChatStore, settings: &crate::settings::Settings, room_name: &str, row: &Row) {
    if settings.words(crate::shared_rooms::SHARED_ROOMS_KEY).is_empty() {
        return;
    }
    if !is_minted(room_name)
        || standing::is_standing_room(room_name)
        || is_pair(room_name)
        || room_name.starts_with(crate::store::DM_PREFIX)
        || room_name.starts_with("meld-blind-")
    {
        return;
    }
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    let from = rows_text(row, "from");
    if text.is_empty() || from.is_empty() {
        return;
    }
    let Some(epoch) = seed_stamp(text).or_else(|| epoch_stamp(text)) else {
        return;
    };
    let is_seed = seed_stamp(text) == Some(epoch);
    let (convener, seed_text) = if is_seed {
        (Some(from.clone()), text.to_owned())
    } else {
        let Ok(room) = Room::read(store, room_name) else { return };
        let (_, c, Some(s)) = room.seed(Some(epoch), false) else { return };
        (c, s)
    };
    let Some(project) = share_project(&seed_text) else {
        return;
    };
    let Some(word) = mirror_word(row, epoch, is_seed) else {
        return;
    };
    let is_service = from == meeting::WAKE_SENDER;
    let question = seed_question(&seed_text).unwrap_or_else(|| room_name.to_owned());
    let mut parties: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<String>, seat: &str| {
        if !seat.is_empty() && !has(list, seat) {
            list.push(seat.to_owned());
        }
    };
    if let Some(c) = convener.as_deref() {
        push_unique(&mut parties, c);
    }
    for p in invited(&seed_text) {
        push_unique(&mut parties, &p);
    }
    if !is_service && word == "in" {
        push_unique(&mut parties, &from);
    }
    let body = clean_mirror_body(text, is_seed);
    let row_id = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
    let request_id = match row_id {
        Some(id) => {
            let candidate = format!("meld-{room_name}-{id}");
            if candidate.len() <= 200 {
                candidate
            } else {
                format!("meld-{}", &fleetd_infra::crypto::sha256_hex(candidate.as_bytes())[..32])
            }
        }
        None => {
            let key = format!("{room_name}\0{epoch}\0{from}\0{word}\0{body}");
            format!("meld-{}", &fleetd_infra::crypto::sha256_hex(key.as_bytes())[..32])
        }
    };
    let meld = fleetd_room::Meld { question: question.clone(), parties };
    if let Err(err) = crate::shared_rooms::SharedRooms::for_store(store).mirror_meld_turn(
        &project,
        room_name,
        &question,
        meld,
        &from,
        is_service,
        &request_id,
        &body,
        word,
    ) {
        eprintln!("fleet chat meld: mirror of {room_name} to shared project {project} failed (local meld unaffected): {err}");
    }
}

#[cfg(test)]
mod prod_panic_audit2_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn run_meld(args: &[&str]) -> PyJson {
        let dir = std::env::temp_dir().join(format!(
            "fleet-meld-door-audit2-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let chat = dir.join("chat");
        let global = dir.join("global");
        let _ = std::fs::create_dir_all(&chat);
        let _ = std::fs::create_dir_all(&global);
        let store = ChatStore::new(&chat, &global);
        let settings = crate::settings::Settings::new(&global);
        let wake = crate::wait::WakePlane::new();
        let poster = Poster::new(&store, &settings, &wake, crate::postop::Caller {
                name: "tester".into(),
                public_key_hex: String::new(),
                principal_id: None,
                project_id: None,
            });
        let review = |_: &str, _: &[String]| BTreeMap::new();
        let out = answer(
            &store,
            &poster,
            Request {
                via: "meld",
                args: args.iter().map(|s| (*s).to_string()).collect(),
                body: None,
                client: json!({}),
                session: None,
            },
            &review,
        );
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn prod_panic_audit2_empty_args_defaults_to_status() {
        let out = run_meld(&[]);
        assert_eq!(out.get("rc"), Some(&PyJson::int(0)));
    }

    #[test]
    fn prod_panic_audit2_recv_flag_only_no_panic() {
        let out = run_meld(&["recv", "--timeout", "5"]);
        assert_eq!(out.get("rc"), Some(&PyJson::int(2)));
    }

    #[test]
    fn a_help_ask_behind_the_room_of_a_meld_call_is_help() {
        let usage_starts = "usage: fleet chat meld invite";
        for args in [
            &["recv", "meld-1-x", "--help"][..], &["recv", "meld-1-x", "--timeout", "5", "-h"], &["recv", "meld-0-standing-peer-tester", "--help"],
            &["status", "meld-1-x", "--help"], &["join", "meld-1-x", "--help"], &["leave", "meld-1-x", "--help"], &["agree", "meld-1-x", "1234abc", "--help"],
            &["pack", "meld-1-x", "--help"], &["invite", "peer", "--help"], &["say", "meld-1-x", "--help"],
        ] {
            let out = run_meld(args);
            assert!(out.get("rc") == Some(&PyJson::int(0)) && format!("{out:?}").contains(usage_starts), "{args:?} is a help ask: {out:?}");
        }
        for args in [&["say", "meld-1-x", "try", "it", "with", "--help"][..], &["say", "meld-1-x", "--", "--help"]] {
            assert!(!format!("{:?}", run_meld(args)).contains(usage_starts), "{args:?} is a text");
        }
    }

    #[test]
    fn prod_panic_audit2_say_flag_only_no_panic() {
        let out = run_meld(&["say", "--marker", "YIELD"]);
        assert_eq!(out.get("rc"), Some(&PyJson::int(2)));
    }

    #[test]
    fn prod_panic_audit2_invite_flag_only_no_panic() {
        let out = run_meld(&["invite", "--into", "meld-1-x"]);
        assert_eq!(out.get("rc"), Some(&PyJson::int(2)));
    }

    /// danger: reached-people: meld say --again before the room must let an asked row through, and `-- --again` must keep literal body
    #[test]
    fn meld_say_again_passes_after_row_ask_and_protects_literal_after_double_dash() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "fleet-meld-rowask-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let chat = dir.join("chat");
        let global = dir.join("global");
        std::fs::create_dir_all(chat.join("dm")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(chat.join(".roster.json"), json!({"tester": {}, "peer": {}}).to_string()).unwrap();
        std::fs::write(global.join("settings.json"), json!({"chat.row_ask": ["tester=200/600"]}).to_string()).unwrap();
        let store = ChatStore::new(&chat, &global);
        let settings = crate::settings::Settings::new(&global);
        let wake = crate::wait::WakePlane::new();
        let poster = Poster::new(
            &store,
            &settings,
            &wake,
            crate::postop::Caller { name: "tester".into(), public_key_hex: String::new(), principal_id: None, project_id: None },
        );
        let room = "meld-0-standing-peer-tester";
        let rp = store.room_path(room);
        std::fs::create_dir_all(rp.parent().unwrap()).unwrap();
        let seed = json!({"id": "0000000000a1", "from": "peer", "ts": crate::readop::epoch_ts(crate::readop::now_epoch() - 60), "text": "@tester [STANDING-OPEN] pair=peer,tester by=peer | topic"});
        writeln!(std::fs::OpenOptions::new().create(true).append(true).open(&rp).unwrap(), "{seed}").unwrap();
        let review = |_: &str, _: &[String]| BTreeMap::new();
        let call = |args: &[&str]| {
            answer(
                &store,
                &poster,
                Request { via: "meld", args: args.iter().map(|s| (*s).to_string()).collect(), body: None, client: json!({}), session: None },
                &review,
            )
        };
        let long = "detail ".repeat(45);
        let post_text = |out: &PyJson| -> String {
            match out.get("posts") {
                Some(PyJson::Array(a)) => a
                    .first()
                    .and_then(|p| p.get("row"))
                    .and_then(|r| r.get("text"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
                _ => String::new(),
            }
        };

        // 1. Overlong meld say is refused once, then `say --again <room> <text>` passes without `--again` in text.
        let asked = call(&["say", room, &long]);
        assert_eq!(asked.get("rc"), Some(&PyJson::int(1)), "{asked:?}");
        let ok_before = call(&["say", "--again", room, &long]);
        assert_eq!(ok_before.get("rc"), Some(&PyJson::int(0)), "say --again ROOM TEXT must succeed: {ok_before:?}");
        let body_before = post_text(&ok_before);
        assert!(body_before.contains("detail") && !body_before.contains("--again"), "{body_before}");

        // 2. Next overlong say is refused once, then `say <room> --again <text>` passes without `--again` in text.
        let asked2 = call(&["say", room, &long]);
        assert_eq!(asked2.get("rc"), Some(&PyJson::int(1)), "{asked2:?}");
        let ok_after = call(&["say", room, "--again", &long]);
        assert_eq!(ok_after.get("rc"), Some(&PyJson::int(0)), "say ROOM --again TEXT must succeed: {ok_after:?}");
        let body_after = post_text(&ok_after);
        assert!(body_after.contains("detail") && !body_after.contains("--again"), "{body_after}");

        // 3. Next overlong say is refused once, then `say <room> <text> --again` passes without `--again` in text.
        let asked3 = call(&["say", room, &long]);
        assert_eq!(asked3.get("rc"), Some(&PyJson::int(1)), "{asked3:?}");
        let ok_tail = call(&["say", room, &long, "--again"]);
        assert_eq!(ok_tail.get("rc"), Some(&PyJson::int(0)), "say ROOM TEXT --again must succeed: {ok_tail:?}");
        let body_tail = post_text(&ok_tail);
        assert!(body_tail.contains("detail") && !body_tail.contains("--again"), "{body_tail}");

        // 4. Literal `-- --again` keeps `--again` as the body text instead of stripping it into an empty body.
        let lit = call(&["say", room, "--", "--again"]);
        assert_eq!(lit.get("rc"), Some(&PyJson::int(0)), "say ROOM -- --again must post literal text: {lit:?}");
        assert!(post_text(&lit).contains("--again"), "{}", post_text(&lit));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: owed_melds re-reads multi-MB standing meld rooms from disk on every owed-by-refresh when chat.rows.hold evicts them
    #[test]
    fn owed_melds_caches_settled_standing_meld_rooms_and_invalidates_on_append() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "fleet-owed-melds-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let global = dir.join("global");
        let chat = dir.join("chat");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        // Force chat.rows.hold eviction pressure (256 KiB cap vs ~1.4 MiB standing meld room).
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"chat.rows_hold_bytes": 262144}).to_string(),
        )
        .unwrap();
        let store = ChatStore::new(&chat, &global);
        let settings = crate::settings::Settings::new(&global);
        let room = "meld-0-standing-seat-a-seat-b";
        let rp = store.room_path(room);
        let pad = "m".repeat(2048);
        let now = crate::readop::now_epoch();
        let iso = fleetd_infra::time::epoch_ts;
        let mut body = String::new();
        // 10 historical epochs (~1.3 MiB) + 1 live epoch 11 where seat-b owes a turn.
        for ep in 1..=10i64 {
            for j in 0..60usize {
                let row = serde_json::json!({
                    "id": format!("aa{ep:04x}{j:06x}"),
                    "ts": iso(now - 86_400),
                    "from": "seat-a",
                    "text": format!("[MELD e:{ep}] old turn {j} {pad}"),
                });
                body.push_str(&row.to_string());
                body.push('\n');
            }
        }
        let seed_row = serde_json::json!({
            "id": "cc0000000001",
            "ts": iso(now - 7_200),
            "from": "seat-a",
            "text": "[MELD e:11] PROBLEM: standing cache check | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=24h quote=on\n[HOLD]",
            "meld_marker": "HOLD",
        });
        body.push_str(&seed_row.to_string());
        body.push('\n');
        let join_row = serde_json::json!({
            "id": "cc0000000002",
            "ts": iso(now - 7_100),
            "from": "seat-b",
            "text": "@seat-a [MELD e:11] READY:11 (seat-b joined)",
        });
        body.push_str(&join_row.to_string());
        body.push('\n');
        let take_row = serde_json::json!({
            "id": "cc0000000003",
            "ts": iso(now - 3_600),
            "from": "seat-a",
            "text": "@seat-b [MELD e:11] seat-a take [YIELD]",
            "meld_marker": "YIELD",
        });
        body.push_str(&take_row.to_string());
        body.push('\n');
        std::fs::write(&rp, &body).unwrap();
        std::fs::write(
            chat.join(format!("{room}.meldread.{}.json", seat_key("seat-b"))),
            serde_json::json!({"room": room}).to_string(),
        )
        .unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let cold = owed_melds(&store, &settings, "seat-b", 300, now).0;
        assert_eq!(cold.len(), 1, "expected seat-b to owe a take before close: {cold:?}");

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..10 {
            let warm = owed_melds(&store, &settings, "seat-b", 300, now).0;
            assert_eq!(warm.len(), 1);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        eprintln!("[METRIC owed_melds_10x_standing] warm_rchar={warm_rchar}");
        assert!(
            warm_rchar < 128 * 1024,
            "10x warm owed_melds over 1.3 MiB standing meld read {warm_rchar} B (expected < 128 KiB)"
        );

        // Appending an ABORT row must invalidate the cache immediately so seat-b no longer owes it.
        let mut f = std::fs::OpenOptions::new().append(true).open(&rp).unwrap();
        let abort = serde_json::json!({
            "id": "cc0000000004",
            "ts": iso(now - 30),
            "from": "seat-a",
            "text": "[MELD e:11] done [ABORT]",
            "meld_marker": "ABORT",
        });
        f.write_all(format!("{abort}\n").as_bytes()).unwrap();
        f.flush().unwrap();
        let after = owed_melds(&store, &settings, "seat-b", 300, now + 60).0;
        assert!(after.is_empty(), "aborted meld must clear owed_melds immediately: {after:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: load_cached_meld_room keyed on unsettled FileStamp so a same-second rewrite could serve stale meld epochs
    #[test]
    fn load_cached_meld_room_requires_settled_stamp_and_does_not_cache_racy_writes() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-meld-room-settled-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let global = dir.join("global");
        let chat = dir.join("chat");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        let store = ChatStore::new(&chat, &global);
        let room = "meld-0-racy-seat-a-seat-b";
        let rp = store.room_path(room);
        let now = crate::readop::now_epoch();
        let iso = fleetd_infra::time::epoch_ts;
        let row1 = serde_json::json!({
            "id": "dd0000000001",
            "ts": iso(now - 60),
            "from": "seat-a",
            "text": "[MELD e:1] PROBLEM: first | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=24h quote=on\n[HOLD]",
            "meld_marker": "HOLD",
        });
        std::fs::write(&rp, format!("{row1}\n")).unwrap();

        // Inside the 2s racy window: load_cached_meld_room must read fresh and NOT insert into MELD_ROOM_CACHE.
        let first = load_cached_meld_room(&store, room).expect("read racy room");
        assert_eq!(first.newest_seed.0, Some(1));
        assert!(
            !meld_room_cache().lock().unwrap_or_else(|e| e.into_inner()).entries.contains_key(&rp),
            "racy room file must not be cached inside the 2s settle window"
        );

        // Same-length rewrite inside the racy window must be observed immediately (epoch 2, not stale epoch 1).
        let row2 = serde_json::json!({
            "id": "dd0000000002",
            "ts": iso(now - 60),
            "from": "seat-a",
            "text": "[MELD e:2] PROBLEM: edits | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=24h quote=on\n[HOLD]",
            "meld_marker": "HOLD",
        });
        std::fs::write(&rp, format!("{row2}\n")).unwrap();
        let second = load_cached_meld_room(&store, room).expect("read rewritten racy room");
        assert_eq!(second.newest_seed.0, Some(2));
        assert!(
            !meld_room_cache().lock().unwrap_or_else(|e| e.into_inner()).entries.contains_key(&rp),
            "rewritten racy room file must remain uncached until settled"
        );

        // Once settled past the 2s racy window, load_cached_meld_room caches it and serves warm hits.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let settled = load_cached_meld_room(&store, room).expect("read settled room");
        assert_eq!(settled.newest_seed.0, Some(2));
        assert!(
            meld_room_cache().lock().unwrap_or_else(|e| e.into_inner()).entries.contains_key(&rp),
            "settled room file must enter MELD_ROOM_CACHE"
        );
        let hit = load_cached_meld_room(&store, room).expect("warm hit");
        assert!(Arc::ptr_eq(&settled, &hit), "warm settled load must hit MELD_ROOM_CACHE");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: chat.meld.room_cache byte accounting omitted Said.text/from copies, undercounting heap memory by ~2x
    #[test]
    fn build_cached_meld_room_accounts_for_said_text_and_heap_strings() {
        let now = crate::readop::now_epoch();
        let iso = fleetd_infra::time::epoch_ts;
        let payload = "z".repeat(100_000);
        let rows: Vec<Row> = (0..10usize)
            .map(|i| {
                let mut m = Map::new();
                m.insert("id".into(), json!(format!("ee000000{i:04x}")));
                m.insert("ts".into(), json!(iso(now - 60)));
                m.insert("from".into(), json!("seat-alpha-long-name"));
                let text = if i == 0 {
                    format!(
                        "[MELD e:5] PROBLEM: {payload} | convener=seat-alpha-long-name invited=seat-beta | NORMS: style=pair stall=30m abandon=24h quote=on\n[HOLD]"
                    )
                } else {
                    format!("[MELD e:5] turn {i} {payload} [YIELD]")
                };
                m.insert("text".into(), json!(text));
                m.insert("meld_marker".into(), json!(if i == 0 { "HOLD" } else { "YIELD" }));
                m
            })
            .collect();
        let room = Room::of(rows);
        let cached = build_cached_meld_room(&room);
        let ep = cached.epochs.get(&5).expect("epoch 5 kept");
        let row_bytes: usize = ep
            .rows
            .iter()
            .map(|r| fleetd_infra::heap::json_object_bytes_unsampled(r) as usize)
            .sum();
        let said_string_bytes: usize = ep
            .said
            .iter()
            .flatten()
            .map(|s| s.from.capacity() + s.text.capacity())
            .sum();
        let seed_bytes = cached.newest_seed.1.as_ref().map_or(0, String::capacity)
            + cached.newest_seed.2.as_ref().map_or(0, String::capacity);
        assert!(
            said_string_bytes >= 1_000_000,
            "fixture must carry >= 1 MB of Said text: {said_string_bytes}"
        );
        assert!(
            cached.approx_bytes >= row_bytes + said_string_bytes + seed_bytes,
            "approx_bytes ({}) must include rows ({row_bytes}) + Said strings ({said_string_bytes}) + seed ({seed_bytes})",
            cached.approx_bytes
        );
    }

    /// danger: stuck: owed-asks calling meeting_ended on historical or absent epochs falls through MELD_ROOM_CACHE to full Room::read every PostToolUse and evicts hot rooms from chat.rows.hold
    #[test]
    fn meeting_ended_caches_historical_and_missing_epochs_without_polluting_rows_hold() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "fleet-meeting-ended-hist-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let global = dir.join("global");
        let chat = dir.join("chat");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"chat.rows_hold_bytes": 262144}).to_string(),
        )
        .unwrap();
        let store = ChatStore::new(&chat, &global);
        let settings = crate::settings::Settings::new(&global);
        let room = "meld-0-standing-hist-a-b";
        let rp = store.room_path(room);
        let pad = "h".repeat(2048);
        let now = crate::readop::now_epoch();
        let iso = fleetd_infra::time::epoch_ts;
        let mut body = String::new();
        for ep in 1..=10i64 {
            if ep == 3 || ep == 5 {
                let seed = serde_json::json!({
                    "id": format!("bb{ep:04x}000001"),
                    "ts": iso(now - 3600),
                    "from": "seat-a",
                    "text": format!("[MELD e:{ep}] PROBLEM: hist epoch {ep} | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=24h quote=on\n[HOLD]"),
                    "meld_marker": "HOLD",
                });
                body.push_str(&seed.to_string());
                body.push('\n');
                if ep == 5 {
                    let abort = serde_json::json!({
                        "id": format!("bb{ep:04x}000002"),
                        "ts": iso(now - 3500),
                        "from": "seat-a",
                        "text": format!("[MELD e:{ep}] closed [ABORT]"),
                        "meld_marker": "ABORT",
                    });
                    body.push_str(&abort.to_string());
                    body.push('\n');
                }
            }
            for j in 0..60usize {
                let row = serde_json::json!({
                    "id": format!("aa{ep:04x}{j:06x}"),
                    "ts": iso(now - 86_400),
                    "from": "seat-a",
                    "text": format!("[MELD e:{ep}] filler {j} {pad}"),
                });
                body.push_str(&row.to_string());
                body.push('\n');
            }
        }
        let newest = serde_json::json!({
            "id": "cc0000000001",
            "ts": iso(now - 600),
            "from": "seat-a",
            "text": "[MELD e:11] PROBLEM: active | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=24h quote=on\n[HOLD]",
            "meld_marker": "HOLD",
        });
        body.push_str(&newest.to_string());
        body.push('\n');
        let join = serde_json::json!({
            "id": "cc0000000002",
            "ts": iso(now - 500),
            "from": "seat-b",
            "text": "@seat-a [MELD e:11] READY:11 (seat-b joined)",
        });
        body.push_str(&join.to_string());
        body.push('\n');
        std::fs::write(&rp, &body).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        // Prime: latest epoch 11 is in cached.epochs; epochs 3 (live) and 5 (aborted) are historical; 99 is absent.
        assert_eq!(meeting_ended(&store, &settings, "seat-b", room, Some(3), now), Some(false));
        assert_eq!(meeting_ended(&store, &settings, "seat-b", room, Some(5), now), Some(true));
        assert_eq!(meeting_ended(&store, &settings, "seat-b", room, Some(99), now), None);

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..10 {
            assert_eq!(meeting_ended(&store, &settings, "seat-b", room, Some(3), now), Some(false));
            assert_eq!(meeting_ended(&store, &settings, "seat-b", room, Some(5), now), Some(true));
            assert_eq!(meeting_ended(&store, &settings, "seat-b", room, Some(99), now), None);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        eprintln!("[METRIC meeting_ended_10x_hist_and_missing] warm_rchar={warm_rchar}");
        assert!(
            warm_rchar < 128 * 1024,
            "10x warm meeting_ended over historical+missing epochs read {warm_rchar} B (expected < 128 KiB)"
        );

        // Appending an ABORT for historical epoch 3 must invalidate immediately so meeting_ended flips to Some(true).
        let mut f = std::fs::OpenOptions::new().append(true).open(&rp).unwrap();
        let abort3 = serde_json::json!({
            "id": "cc0000000003",
            "ts": iso(now - 10),
            "from": "seat-a",
            "text": "[MELD e:3] done [ABORT]",
            "meld_marker": "ABORT",
        });
        f.write_all(format!("{abort3}\n").as_bytes()).unwrap();
        f.flush().unwrap();
        assert_eq!(
            meeting_ended(&store, &settings, "seat-b", room, Some(3), now + 10),
            Some(true),
            "appending ABORT for historical epoch 3 must invalidate cached extra_epochs immediately"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: historical epochs can leave a quiet cache over its byte bound until the next read.
    #[test]
    fn the_meld_room_cache_byte_bound_counts_each_rooms_extra_epochs() {
        let mut cache = MeldRoomCache::default();
        let sub = Arc::new(Room::of(Vec::new()));
        let bytes = room_approx_bytes(&sub);
        let mut put = |name: &str, entry_bytes: usize, tick: u64| {
            let stamp = FileStamp { dev: 0, ino: tick, len: 0, mtime: 0, mtime_nsec: 0, ctime: 0, ctime_nsec: 0 };
            let room = Arc::new(build_cached_meld_room(&sub));
            cache.total_bytes += entry_bytes;
            cache.entries.insert(PathBuf::from(name), MeldRoomEntry { stamp, room: Arc::clone(&room), entry_bytes, tick });
            room
        };
        put("old", bytes, 1);
        let current = put("current", MELD_ROOM_CACHE_MAX_BYTES - bytes - 1, 2);
        assert_eq!(cache.charge(), MELD_ROOM_CACHE_MAX_BYTES - 1);
        let rooms = Mutex::new(cache);

        current.insert_extra_epoch(&rooms, 1, Arc::clone(&sub));
        {
            let held = rooms.lock().unwrap();
            assert_eq!(held.entries.len(), 1, "adding history must trim immediately");
            assert!(held.entries.contains_key(&PathBuf::from("current")), "the least recent room goes first");
            assert_eq!(held.charge(), MELD_ROOM_CACHE_MAX_BYTES - 1);
        }
        let second = Arc::new(Room::of(Vec::new()));
        current.insert_extra_epoch(&rooms, 2, Arc::clone(&second));
        assert_eq!(rooms.lock().unwrap().charge(), 0, "even the current room can outgrow the bound");
        assert!(Arc::ptr_eq(&current.get_extra_epoch(2).unwrap(), &second));
    }

    /// danger: stuck: stray .meldread files pointing at ordinary multi-MB project rooms caused owed_melds to re-read the entire project log on every refresh
    #[test]
    fn owed_melds_skips_non_meld_room_meldread_without_reading_it() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "fleet-owed-melds-skip-nonmeld-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let (global, chat) = (dir.join("global"), dir.join("chat"));
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(global.join("settings.json"), serde_json::json!({}).to_string()).unwrap();
        let store = ChatStore::new(&chat, &global);
        let settings = crate::settings::Settings::new(&global);
        let now = crate::readop::now_epoch();
        let iso = fleetd_infra::time::epoch_ts;

        // Seed a real meld room where seat-b owes a turn, plus a ~1.5 MiB ordinary project room with a stray .meldread file.
        let meld_room = "meld-0-standing-seat-a-seat-b";
        let seed_rows = [
            serde_json::json!({"id": "dd0000000001", "ts": iso(now - 7_200), "from": "seat-a", "text": "[MELD e:1] PROBLEM: non-meld guard | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=24h quote=off\n[HOLD]", "meld_marker": "HOLD"}),
            serde_json::json!({"id": "dd0000000002", "ts": iso(now - 7_100), "from": "seat-b", "text": "@seat-a [MELD e:1] READY:1 (seat-b joined)"}),
            serde_json::json!({"id": "dd0000000003", "ts": iso(now - 3_600), "from": "seat-a", "text": "@seat-b [MELD e:1] seat-a take [YIELD]", "meld_marker": "YIELD"}),
        ];
        std::fs::write(store.room_path(meld_room), seed_rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        std::fs::write(chat.join(format!("{meld_room}.meldread.{}.json", seat_key("seat-b"))), serde_json::json!({"room": meld_room}).to_string()).unwrap();

        let proj_room = "project-chat";
        let proj_path = store.room_path(proj_room);
        let pad = "p".repeat(2048);
        let mut proj_body = String::with_capacity(1_600_000);
        for i in 0..700usize {
            let row = serde_json::json!({"id": format!("ee{i:010x}"), "ts": iso(now - 60), "from": "seat-a", "text": format!("chat row {i} {pad}")});
            proj_body.push_str(&row.to_string());
            proj_body.push('\n');
        }
        std::fs::write(&proj_path, &proj_body).unwrap();
        std::fs::write(chat.join(format!("{proj_room}.meldread.{}.json", seat_key("seat-b"))), serde_json::json!({"room": proj_room, "self": "seat-b", "epoch": 1}).to_string()).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let cold = owed_melds(&store, &settings, "seat-b", 300, now).0;
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].room, meld_room);

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for k in 0..5usize {
            // Active project rooms receive regular chat traffic between owed-by-refresh ticks.
            let mut f = std::fs::OpenOptions::new().append(true).open(&proj_path).unwrap();
            let extra = serde_json::json!({"id": format!("ef{k:010x}"), "ts": iso(now), "from": "seat-a", "text": "ping"});
            writeln!(f, "{extra}").unwrap();
            let warm = owed_melds(&store, &settings, "seat-b", 300, now).0;
            assert_eq!(warm.len(), 1);
            assert_eq!(warm[0].room, meld_room);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        eprintln!("[METRIC owed_melds_5x_non_meld] warm_rchar={warm_rchar}");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(warm_rchar < 128 * 1024, "5x owed_melds with stray non-meld .meldread read {warm_rchar} B (expected < 128 KiB)");
    }

    #[test]
    fn an_invite_to_a_seat_that_has_not_begun_is_warned_unrostered() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-meld-invite-reach-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let chat = dir.join("chat");
        let global = dir.join("global");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::write(chat.join(".roster.json"), json!({"tester": {"project": "fleet"}, "other": {"project": "fleet"}}).to_string()).unwrap();
        // newseat's record exists (it is registered) but it never joined: no roster row, no beacon — NOT-BEGUN.
        std::fs::write(global.join("seats").join("newseat.json"), json!({"seat": "newseat"}).to_string()).unwrap();
        let store = ChatStore::new(&chat, &global);
        let settings = crate::settings::Settings::new(&global);
        let wake = crate::wait::WakePlane::new();
        let poster = Poster::new(&store, &settings, &wake, crate::postop::Caller {
            name: "tester".into(),
            public_key_hex: String::new(),
            principal_id: None,
            project_id: None,
        });
        let review = |_: &str, _: &[String]| BTreeMap::new();
        let out = answer(
            &store,
            &poster,
            Request {
                via: "meld",
                args: ["invite", "newseat", "settle the queue"].iter().map(|s| (*s).to_string()).collect(),
                body: None,
                client: json!({}),
                session: None,
            },
            &review,
        );
        let text = fleetd_infra::pyjson::dumps(&out);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.get("rc"), Some(&PyJson::int(0)), "{text}");
        assert!(text.contains("NOT on the chat roster"), "{text}");
    }
}
