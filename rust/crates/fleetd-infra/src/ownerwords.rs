//! Where the owner's record lives: `quote_check.record_file` and the two files kept beside it, resolved ONCE for every
//! reader and writer. The prompt-time writer (fleetd-hooks `settle::ownerwords`), the hook readers (`facts::ownerwords`,
//! `settle::directives`, `settle::ownerask`) and duty 9's `fleet chat ack <owner-directive|rel-id> done|reopen|slug`
//! (fleetd-chat `ackop`) all call [`record_path`], so a directive the writer records is one the ack can close.

use crate::shell::is_py_space;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The whole plan, not just the tasks still missing. The carry is beside the owner's words:
/// never copy a judge's prose into it. Only a list of single-letter labels and numeric task ids.
pub fn part_index(parts: &[serde_json::Value]) -> String {
    if parts.len() < 2 { return String::new(); }
    let mut refs = Vec::new();
    for part in parts {
        let Some(task) = part.get("task").and_then(|t| t.as_str()) else { continue };
        let Some(n) = crate::taskid::num_id(task) else { continue };
        if task != format!("task/{n}") { continue; }
        let label = part.get("what").and_then(|w| w.as_str()).and_then(|s| s.split_once(':'))
            .map(|(prefix, _)| prefix).filter(|s| {
                s.split(", ").enumerate().all(|(i, l)| i < 26 && matches!(l.as_bytes(), [b'A'..=b'Z']))
            });
        refs.push(match label { Some(l) => format!("{l}: {task}"), None => task.to_owned() });
    }
    refs.join("; ")
}

/// The setting that names the record.
pub const RECORD_KEY: &str = "quote_check.record_file";
/// Its catalog default (shipped_fleet.json).
pub const DEFAULT_RECORD_FILE: &str = "{global}/.state/owner-words.jsonl";

/// `ownerwords.record_path()`: `raw` (the setting; absent or blank is the default) with `{global}` the fleet global
/// dir, `{fleet}` its parent and a leading `~/` the daemon's home (`home`, else `$HOME`).
pub fn record_path(global: &Path, raw: Option<&str>, home: Option<&str>) -> PathBuf {
    let raw = raw.filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_RECORD_FILE);
    let fleet = global.parent().unwrap_or(global);
    let expanded = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    if let Some(rest) = expanded.strip_prefix("~/") {
        let home = home.filter(|s| !s.is_empty()).map(str::to_string).or_else(|| std::env::var("HOME").ok().filter(|s| !s.is_empty()));
        if let Some(h) = home {
            return PathBuf::from(format!("{}/{rest}", h.trim_end_matches('/')));
        }
    }
    PathBuf::from(expanded)
}

fn beside(record: &Path, suffix: &str) -> PathBuf {
    let s = record.to_string_lossy();
    PathBuf::from(format!("{}.{suffix}.jsonl", s.strip_suffix(".jsonl").unwrap_or(&s)))
}

pub fn acts_path(record: &Path) -> PathBuf {
    beside(record, "directives")
}

pub fn withdrawn_path(record: &Path) -> PathBuf {
    beside(record, "withdrawn")
}

/// What he pressed on a card with no word typed (fleetd-chat `ownerproof::dm_with_did`): owner-words.jsonl ->
/// owner-words.presses.jsonl, beside it and never in it, since a button's words are none of his.
pub fn presses_path(record: &Path) -> PathBuf {
    beside(record, "presses")
}

/// What another person typed or pressed here: owner-words.jsonl -> owner-words.people.jsonl, beside it and never in it. A
/// release from before [`of_another`] reads every console row of the record as the owner's, and never opens this file.
pub fn people_path(record: &Path) -> PathBuf {
    beside(record, "people")
}

/// Whether a row names a person who is not the owner of this computer. `person` says who it was and what he was then,
/// `{"id", "name", "role", "by"}`: the owner is `role` "owner" by this Fleet's own list (`by` "local"), so the owner of a project
/// at a linked home ("linked") or on this Fleet's own list ("local_project") is another person here. No field: the owner's row, as every row was before there was a second person. A
/// `person` that does not say all of that is somebody else.
pub fn of_another(row: &serde_json::Map<String, serde_json::Value>) -> bool {
    row.get("person").is_some_and(|who| who["by"] != "local" || who["role"] != "owner")
}

/// The home, as its address names it, where the owner typed this row's words himself, signed in there with the account that he bound
/// to himself by his press (`chat.owner_writes_there`), and which said so once more when the turn they opened began. `there` says all of
/// where they stand: `{"home", "project", "account", "way", "event"}`. The row names him as an account of a linked home, so a release
/// from before this reads somebody else's words ([`of_another`]); one that lacks any of that, or names two accounts, is somebody else's.
pub fn typed_there(row: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    let (there, who) = (row.get("there")?, row.get("person")?);
    let said = |of: &serde_json::Value, key: &str| of[key].as_str().filter(|s| !s.trim().is_empty()).is_some();
    let whole = ["home", "project", "account", "event"].iter().all(|key| said(there, key)) && matches!(there["way"].as_str(), Some("page" | "discord"));
    let him = who["by"] == "linked" && who["role"] == "owner" && who["id"] == there["account"];
    (row.get("speaker_by").is_some_and(|by| by == "linked") && whole && him).then(|| there["home"].as_str())?
}

/// The one owner prompt behind a record row: its stamp and its words.
pub fn twin_key(at: &str, words: &str) -> Option<String> {
    (!at.is_empty()).then(|| format!("{at}\u{0}{words}"))
}

/// What he typed at a joined home ([`typed_there`]), or a DM he typed in his console (fleetd-chat `ownerproof::keep_typed` keeps it whole, its lane in `place.room`): only he and that
/// seat read it, so a reader that writes where every seat reads leaves its words out.
pub fn private(row: &serde_json::Map<String, serde_json::Value>) -> bool {
    if typed_there(row).is_some() { return true; }
    row.get("speaker_by").and_then(|v| v.as_str()) == Some("console")
        && row.get("place").and_then(|p| p.get("room")).and_then(|v| v.as_str()).is_some_and(|room| room.starts_with("dm-"))
}

/// The head of a record id taken from a program's own list of what stood in its box (fleetd-hooks `agy_typed_row`). The list names
/// no typist, and that fleet did not type a line does not say who did.
pub const LISTED_ID: &str = "agy-";

/// Where in his console a message was sent from, as the console's own server decided it; a record row says it in `device`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SentFrom {
    /// A signed-in device of his: on his network login (`console.owner_logins`) or named in `console.owner_devices`, and no
    /// machine that agents run on (`console.worker_devices`).
    Device,
    /// The hub's own address: no device is known there.
    Hub,
    /// A call from his phone: he spoke it and typed nothing.
    Phone,
}

/// From this stamp on a console row that does not say where it was sent from proves nobody.
const DEVICE_SAID_FROM: &str = "2026-12-24T14:00:00Z";

impl SentFrom {
    pub fn word(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Hub => "hub",
            Self::Phone => "phone",
        }
    }
}

/// The words of a record row that a trusted source gives to the person at the keys, or who else they are from. The one door
/// from the record to proof: an order, a grant and a quote of his stand on `Ok` alone; an `Err` row is context, shown as not
/// proven. Two sources give a row to a person: his console, for that very message from a signed-in device of his, and Claude Code's own stamp on
/// that prompt (human, typed or queued; both writers ask it), which a tool typing into a pane gets too, so a program's
/// part is taken out by its fixed heads. A third: a joined home that he bound his account of, for what he typed there ([`typed_there`]). WHICH name of his it was is the row's `speaker`; another person's row is never his ([`of_another`]).
pub fn attributed(row: &serde_json::Map<String, serde_json::Value>) -> Result<std::borrow::Cow<'_, str>, &'static str> {
    let word = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or("");
    if typed_there(row).is_some() {
        return Ok(word("text").into());
    }
    if of_another(row) {
        return Err("another person, not the owner");
    }
    if word("speaker_by") == "console" {
        return match row.get("device").map(|d| d.as_str().unwrap_or("")) {
            // No field: written before the record said it; each of those came from a device of his. A later row must say it.
            None if (1..).contains(&word("at").len()) && word("at") < DEVICE_SAID_FROM => Ok(word("text").into()),
            None => Err("a device the record does not name"),
            Some(d) if d == SentFrom::Device.word() || d == "listed" => Ok(word("text").into()),
            Some(d) if d == SentFrom::Hub.word() => Err("the hub's own address, where no device is known"),
            Some(d) if d == SentFrom::Phone.word() => Err("a call by phone, where nothing was typed"),
            Some(_) => Err("a device the record does not name"),
        };
    }
    if word("id").starts_with(LISTED_ID) {
        return Err("someone its list does not name");
    }
    crate::programtext::typed_part(word("text")).ok_or("a program")
}

/// The seat a message he typed in his console was sent to, as the words typed at a pane stand at that pane's seat: a private
/// message that proves him ([`attributed`]) names one, and so does a question he typed at a joined home; a room post is typed to nobody.
pub fn sent_to(row: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    let word = |k: &str| row.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    word("to").filter(|_| matches!(word("speaker_by"), Some("console" | "linked")) && attributed(row).is_ok())
}

/// The seat he spoke to by phone, on the row of what was heard there; None on every other row. Those words are context: he
/// typed none of them, so [`attributed`] gives them to nobody, and whoever shows them says that they were heard.
pub fn phoned_to(row: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    let word = |k: &str| row.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    word("to").filter(|_| word("speaker_by") == Some("console") && word("device") == Some(SentFrom::Phone.word()) && !of_another(row))
}

/// How a reader is told of such a row, its record's id cut to `short`.
pub fn heard_by_phone(short: &str) -> String {
    format!("heard by phone, record {short}, not typed")
}

/// A transcript backfill has a session but no seat. Read the same binds as chat ack, but a
/// session bound to different seats cannot prove where a historical prompt was typed.
fn sessions_at(record: &Path, seat: &str) -> Option<HashMap<String, bool>> {
    let bytes = crate::fs::read_regular(&acts_path(record)).ok()?;
    let mut sessions = HashMap::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let row: serde_json::Value = serde_json::from_slice(line).ok()?;
        if row["act"].as_str()? != "bind" {
            continue;
        }
        let session = row["session"].as_str()?;
        let bound = row["seat"].as_str()?;
        if !session.trim().is_empty() {
            *sessions.entry(session.to_owned()).or_insert(true) &= !bound.trim().is_empty() && bound.eq_ignore_ascii_case(seat);
        }
    }
    Some(sessions)
}

/// The id of the record row `said` names that is his own word given after `since` (epoch seconds), or why none is. Whoever
/// relays him to undo what he set himself names it: a row's id, or its first [`CITED`] characters or more. A row counts when a
/// person's words stand in it ([`attributed`]), that person is one of `owners`, and it is not withdrawn; with `at`, only when he
/// said it to that seat, at its pane or in his console.
pub fn later_word(record: &Path, said: &str, owners: &[String], since: f64, at: Option<&str>) -> Result<String, String> {
    let named: Vec<String> = said.split(|c: char| !c.is_ascii_hexdigit() && c != '-').map(|w| w.trim_matches('-').to_ascii_lowercase()).filter(|w| w.len() >= CITED).collect();
    if named.is_empty() {
        return Err("it names no record of his words".into());
    }
    let bytes = crate::fs::read_regular(record).map_err(|e| format!("the record of his words does not read: {e}"))?;
    let mut sessions = None;
    let mut found: BTreeMap<String, Result<(), &'static str>> = BTreeMap::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| named.iter().any(|id| l.windows(id.len()).any(|w| w == id.as_bytes()))) {
        let Ok(serde_json::Value::Object(row)) = serde_json::from_slice(line) else { continue };
        let word = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let id = word("id").to_ascii_lowercase();
        if !named.iter().any(|n| id.starts_with(n.as_str())) {
            continue;
        }
        let speaker = word("speaker").trim().to_lowercase();
        let his = row.get("speaker").is_none_or(|s| s.is_string()) && (matches!(speaker.as_str(), "" | "owner" | "default") || owners.contains(&speaker));
        let later = crate::time::UtcTimestamp::parse_iso_utc(word("at")).is_some_and(|at| at.as_unix_f64() > since);
        let here = at.is_none_or(|seat| {
            word("seat").eq_ignore_ascii_case(seat)
                || sent_to(&row).is_some_and(|to| to.eq_ignore_ascii_case(seat))
                || (row.get("seat").is_none_or(|s| s.is_null())
                    && word("speaker_by") != "console"
                    && !word("session").trim().is_empty()
                    && sessions.get_or_insert_with(|| sessions_at(record, seat).unwrap_or_default()).get(word("session")) == Some(&true))
        });
        let verdict = match (his && attributed(&row).is_ok(), later, here) {
            (false, ..) => Err("is not proven to be his word"),
            (_, false, _) => Err("is older than what he set"),
            (.., false) => Err("was said to another seat"),
            _ => Ok(()),
        };
        found.insert(id, verdict);
    }
    let gone = withdrawn_ids(record)?;
    let mut why = format!("no record {} of his words is kept", named.join(", "));
    for (id, verdict) in found {
        match verdict {
            _ if gone.contains(&id) => why = format!("record {id} was withdrawn"),
            Ok(()) => return Ok(id),
            Err(not) => why = format!("record {id} {not}"),
        }
    }
    Err(why)
}

/// The fewest characters of a record's id that name it, as the quote check cites one.
pub const CITED: usize = 8;

/// The ids withdrawn from `record`: the newest line of its sidecar for an id decides. One that does not read is an error.
fn withdrawn_ids(record: &Path) -> Result<std::collections::BTreeSet<String>, String> {
    let bytes = match crate::fs::read_regular(&withdrawn_path(record)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(format!("the withdrawal record does not read: {e}")),
    };
    let mut gone = std::collections::BTreeSet::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let row: serde_json::Value = serde_json::from_slice(line).map_err(|e| format!("the withdrawal record does not read: {e}"))?;
        let id = row["id"].as_str().unwrap_or("").to_ascii_lowercase();
        match row["act"].as_str() {
            Some("withdraw") => { gone.insert(id); }
            Some("restore") => { gone.remove(&id); }
            _ => return Err("the withdrawal record holds a line it does not know".into()),
        }
    }
    Ok(gone)
}

/// What a model call says when the model was reached and wrote no text (it thought to its token limit): an unusable answer,
/// not an outage. The model-reader doors (`superfan::call_router`) write it and the second-time reader tells the two apart by it.
pub const NO_TEXT: &str = "carried no text block";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReadState {
    /// The record this cursor is in.
    pub record: String,
    /// Every whole row before this byte has been answered (or passed, see `unread_days`).
    pub offset: u64,
    /// Unusable answers to the row at the cursor so far.
    pub tries: u64,
    /// The yeses the model already gave to the row at the cursor, as (row id, its answer): a silence after them loses none.
    pub held: Vec<(String, String)>,
    /// No ask before this clock.
    pub retry_at: f64,
    /// Why the last ask left its message unread; empty when it was answered.
    pub why: String,
    /// Messages passed without a usable answer, by the UTC day he wrote them.
    pub unread_days: BTreeMap<String, u64>,
}

/// How long new words may wait for the reader before they count as unread: it runs after a turn, not at once.
const READ_GRACE_S: f64 = 1800.0;

impl ReadState {
    fn path(global: &Path) -> PathBuf {
        global.join(".state").join("second-time.json")
    }

    /// None when no pass has run here.
    pub fn load(global: &Path) -> Result<Option<Self>, String> {
        match crate::fs::read_regular(&Self::path(global)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("second-time.json does not read: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("second-time.json does not read: {e}")),
        }
    }

    pub fn save(&self, global: &Path) -> Result<(), String> {
        let path = Self::path(global);
        crate::fs::create_private_dirs(&global.join(".state")).map_err(|e| format!("{}: {e}", path.display()))?;
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        crate::fs::replace_atomic(&path, &bytes, crate::fs::ReplaceOptions { mode: 0o600 }).map(|_| ()).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Why the day's count of his repeats is not whole, or None when every message of his was read.
    pub fn unread(global: &Path, day: &str, now: f64) -> Option<String> {
        let state = match Self::load(global) {
            Ok(Some(state)) => state,
            Ok(None) => return Some("no message of his has been read yet".into()),
            Err(why) => return Some(why),
        };
        if let Some(n) = state.unread_days.get(day).filter(|n| **n > 0) {
            return Some(format!("{n} of his messages today got no usable answer"));
        }
        let meta = match std::fs::metadata(&state.record) {
            Ok(meta) => meta,
            Err(e) => return Some(format!("his record does not read: {e}")),
        };
        if meta.len() <= state.offset {
            return None;
        }
        if !state.why.is_empty() {
            return Some(state.why);
        }
        let written = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
        (now - written > READ_GRACE_S).then(|| "his newest messages have waited over 30 minutes for the reader".into())
    }
}

pub const STOP: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "you", "your", "are", "was", "were", "but", "not", "have", "has", "had",
    "his", "her", "him", "she", "they", "them", "their", "there", "then", "than", "what", "when", "where", "which", "who",
    "why", "how", "all", "any", "can", "could", "would", "should", "will", "shall", "just", "about", "into", "from",
    "over", "under", "also", "its", "it's", "i'm", "im", "dont", "don't", "doesnt", "doesn't", "did", "does", "been",
    "being", "our", "ours", "out", "off", "too", "very", "more", "most", "some", "such", "only", "own", "same", "other",
    "each", "few", "both", "here", "now", "get", "got", "let", "lets", "make", "made", "like", "well", "yes", "yeah",
    "okay", "ok",
];

pub fn fold_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201c}' | '\u{201d}' => '"',
        '\u{2014}' | '\u{2013}' => '-',
        _ => c,
    }
}

pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split(is_py_space).filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().map(fold_char));
    }
    out
}

pub fn lower_in_place(flat: &str) -> String {
    flat.chars()
        .map(|c| {
            let mut low = c.to_lowercase();
            match (low.next(), low.next()) {
                (Some(one), None) => one,
                _ => c,
            }
        })
        .collect()
}

pub fn excerpt(flat: &str, at: usize, width: usize) -> String {
    let chars: Vec<char> = flat.chars().collect();
    let end = chars.len().min(at.saturating_sub(width / 2).saturating_add(width));
    let start = end.saturating_sub(width);
    let mut out = String::new();
    if start > 0 {
        out.push('\u{2026}');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('\u{2026}');
    }
    out
}

pub fn strip_pasted(text: &str) -> String {
    strip_pasted_with(text, " ")
}

/// [`strip_pasted`] with `mark` where a block stood, for a reader who must see that something is left out there.
pub fn strip_pasted_with(text: &str, mark: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("<pasted_content") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "<pasted_content".len()..];
        let boundary = after
            .as_bytes()
            .first()
            .is_some_and(|b| !b.is_ascii_alphanumeric() && *b != b'_');
        if !boundary {
            out.push_str("<pasted_content");
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else {
            out.push_str("<pasted_content");
            rest = after;
            continue;
        };
        let inside = &after[gt + 1..];
        out.push_str(mark);
        let mut scan = inside;
        let mut closed = None;
        while let Some(cpos) = scan.find("</pasted_content") {
            let cafter = &scan[cpos + "</pasted_content".len()..];
            let cboundary = cafter
                .as_bytes()
                .first()
                .is_some_and(|b| !b.is_ascii_alphanumeric() && *b != b'_');
            if cboundary {
                if let Some(cgt) = cafter.find('>') {
                    closed = Some(&cafter[cgt + 1..]);
                    break;
                }
            }
            scan = cafter;
        }
        match closed {
            Some(rem) => rest = rem,
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A quote as it is looked up: folded, lowered and cut at its ellipses once, however many prompts are asked for it.
pub struct Span {
    pieces: Vec<String>,
}

impl Span {
    pub fn of(span: &str) -> Self {
        let want = fold(span).to_lowercase();
        let pieces = want.split("...").flat_map(|p| p.split('\u{2026}')).map(|p| p.trim_matches(is_py_space)).filter(|p| !p.is_empty());
        Self { pieces: pieces.map(str::to_owned).collect() }
    }

    pub fn first_piece(&self) -> Option<&str> {
        self.pieces.first().map(String::as_str)
    }

    pub fn within(&self, low: &str) -> Option<usize> {
        let (mut at, mut first) = (0usize, None);
        for piece in &self.pieces {
            let hit = low[at..].find(piece).map(|p| at + p)?;
            first.get_or_insert(hit);
            at = hit + piece.len();
        }
        first
    }
}

/// [`Span::within`] for a quote asked of one text.
pub fn find_span(low: &str, span: &str) -> Option<usize> {
    Span::of(span).within(low)
}

/// 64-bit hash of a folded, lowered word token for compact `WordIndex` lookup.
pub fn word_hash(word: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (word.len() as u64);
    for &b in word.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[derive(Clone, Copy)]
enum Slot {
    One(u32),
    Many(u32),
}

/// Which prompts hold a word, so that a quote is compared with the few prompts that hold its rarest word and never with
/// the whole record. A word is what stands between two spaces of a folded, lowered prompt.
#[derive(Clone, Default)]
pub struct WordIndex {
    prompts: HashMap<u64, Slot>,
    many: Vec<Vec<u32>>,
}

impl WordIndex {
    /// Adds prompt `n`; the numbers only grow.
    pub fn add(&mut self, n: u32, low: &str) {
        for word in low.split(' ').filter(|w| !w.is_empty()) {
            let h = word_hash(word);
            match self.prompts.get_mut(&h) {
                Some(Slot::One(first)) if *first == n => {}
                Some(slot @ Slot::One(_)) => {
                    let Slot::One(first) = *slot else { continue };
                    let idx = self.many.len() as u32;
                    self.many.push(vec![first, n]);
                    *slot = Slot::Many(idx);
                }
                Some(Slot::Many(idx)) => {
                    let v = &mut self.many[*idx as usize];
                    if v.last() != Some(&n) {
                        v.push(n);
                    }
                }
                None => {
                    self.prompts.insert(h, Slot::One(n));
                }
            }
        }
    }

    /// Reclaim spare table and posting-list capacity after a cold load.
    pub fn shrink_to_fit(&mut self) {
        self.prompts.shrink_to_fit();
        for v in &mut self.many {
            v.shrink_to_fit();
        }
        self.many.shrink_to_fit();
    }

    /// The prompts holding `word`, oldest first.
    pub fn holding(&self, word: &str) -> &[u32] {
        match self.prompts.get(&word_hash(word)) {
            Some(Slot::One(n)) => std::slice::from_ref(n),
            Some(Slot::Many(idx)) => self.many[*idx as usize].as_slice(),
            None => &[],
        }
    }

    /// The prompts `span` can stand in, oldest first. A quote may start or end inside a word, so only a word with others of
    /// its piece on both sides is looked up; None when it has none, and then every prompt must be asked.
    pub fn may_hold(&self, span: &Span) -> Option<&[u32]> {
        let inner = |piece| {
            let words: Vec<&str> = str::split(piece, ' ').collect();
            let last = words.len().saturating_sub(1);
            words.into_iter().take(last).skip(1).map(|w| self.holding(w))
        };
        span.pieces.iter().flat_map(|p| inner(p.as_str())).min_by_key(|held| held.len())
    }
}


/// The one append every writer of the record makes, under its folder's lock where it checks an id first.
pub fn append_rows(path: &Path, rows: &[serde_json::Value]) -> Result<usize, String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if rows.is_empty() {
        return Ok(0);
    }
    let Some(parent) = path.parent() else { return Ok(0) };
    crate::fs::create_private_dirs(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let body: String = rows.iter().map(|row| crate::pyjson::dumps_spaced_utf8(&crate::pyjson::PyJson::from(row)) + "\n").collect();
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    let mut fh = crate::fs::open_no_follow(path, &mut opts, true).map_err(|e| format!("{}: {e}", path.display()))?;
    if !fh.metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!("{}: not a regular file", path.display()));
    }
    fh.write_all(body.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    sync_record(path, &fh)?;
    Ok(rows.len())
}

// A successful write only reaches the page cache. Keep both the bytes and the name before
// a caller can report success, including a retry following a failed directory sync.
fn sync_record(path: &Path, file: &std::fs::File) -> Result<(), String> {
    let parent = path.parent().ok_or("the record has no folder")?;
    file.sync_data().and_then(|()| crate::fs::sync_dir(parent)).map_err(|e| format!("cannot sync {}: {e}", path.display()))
}

/// Under the same lock as the id check, re-establish a possibly interrupted append's barrier.
pub fn sync_existing(path: &Path) -> Result<(), String> {
    let file = crate::fs::open_no_follow(path, std::fs::OpenOptions::new().append(true), true)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!("{}: not a regular file", path.display()));
    }
    sync_record(path, &file)
}

impl crate::heap::HeapSize for WordIndex {
    fn heap_bytes(&self) -> usize {
        let cap = self.prompts.capacity();
        let table = if cap == 0 {
            0
        } else {
            let scaled = usize::try_from((cap as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
            scaled
                .checked_next_power_of_two()
                .unwrap_or(usize::MAX)
                .saturating_mul(std::mem::size_of::<(u64, Slot)>().saturating_add(1))
        };
        let many_hdr = self.many.capacity().saturating_mul(std::mem::size_of::<Vec<u32>>());
        let postings: usize = self
            .many
            .iter()
            .map(|v| v.capacity().saturating_mul(std::mem::size_of::<u32>()))
            .fold(0usize, usize::saturating_add);
        table.saturating_add(many_hdr).saturating_add(postings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: login: a console message from a device he never listed would be read as his order
    #[test]
    fn a_console_row_is_his_only_from_a_device_of_his() {
        let row = |device: serde_json::Value| serde_json::json!({"speaker_by": "console", "text": "water the beds", "device": device}).as_object().unwrap().clone();
        for his in [SentFrom::Device.word(), "listed"] {
            assert_eq!(attributed(&row(his.into())).as_deref(), Ok("water the beds"), "{his}");
        }
        for device in [SentFrom::Hub.word().into(), "".into(), "Device".into(), "login".into(), serde_json::Value::Null, true.into()] {
            assert!(attributed(&row(device.clone())).is_err(), "{device}");
        }
        let mut before = row("".into());
        before.remove("device");
        for (at, his) in [("2026-12-22T17:54:06Z", true), ("2026-12-24T14:00:00Z", false), ("2027-01-02T00:00:00Z", false), ("", false)] {
            before.insert("at".into(), at.into());
            assert_eq!(attributed(&before).is_ok(), his, "{at}");
        }
    }

    // danger: login: a second person signed in on the console would give orders, grants and quotes as the owner
    #[test]
    fn another_persons_words_are_never_the_owners() {
        let row = |device: SentFrom, person: serde_json::Value| {
            let row = serde_json::json!({"speaker": "owner", "speaker_by": "console", "device": device.word(), "to": "seat-a", "text": "water the beds", "person": person});
            row.as_object().unwrap().clone()
        };
        let person = |role: &str, by: &str| serde_json::json!({"id": "acct-7", "name": "owner", "role": role, "by": by});
        for other in [person("member", "local"), person("owner", "linked"), person("admin", "linked"), person("Owner", "local"), person("owner", ""),
            serde_json::json!({"id": "acct-7", "role": "owner"}), serde_json::json!({}), serde_json::Value::Null, "owner".into(), serde_json::json!(["owner", "local"])] {
            let typed = row(SentFrom::Device, other.clone());
            assert!(attributed(&typed).is_err() && sent_to(&typed).is_none(), "{other}");
            assert_eq!(phoned_to(&row(SentFrom::Phone, other.clone())), None, "{other}");
            let mut at_a_pane = typed;
            at_a_pane.remove("speaker_by");
            assert!(attributed(&at_a_pane).is_err(), "{other}");
        }
        let his = row(SentFrom::Device, person("owner", "local"));
        assert_eq!((attributed(&his).as_deref(), sent_to(&his)), (Ok("water the beds"), Some("seat-a")));
    }

    // danger: login: a row that a joined home did not wholly vouch for would give orders, grants and quotes as the owner
    #[test]
    fn what_he_typed_at_a_joined_home_is_his_only_with_all_of_where_he_typed_it() {
        let whole = serde_json::json!({"speaker": "owner", "speaker_by": "linked", "to": "seat-a", "text": "water the beds", "person": {"id": "acct-7", "name": "owner", "role": "owner", "by": "linked"},
            "there": {"home": "rooms.example.org", "project": "proj:kites/club", "account": "acct-7", "way": "page", "event": "e1"}});
        let row = |change: &dyn Fn(&mut serde_json::Value)| { let mut row = whole.clone(); change(&mut row); row.as_object().unwrap().clone() };
        let his = row(&|_| {});
        assert_eq!((attributed(&his).as_deref(), sent_to(&his), typed_there(&his)), (Ok("water the beds"), Some("seat-a"), Some("rooms.example.org")));
        assert!(private(&his), "only he and that seat read it, and it grants nothing");
        for key in ["home", "project", "account", "way", "event"] {
            for bad in [serde_json::Value::Null, " ".into(), 7.into(), "other".into()] {
                if bad == "other" && !matches!(key, "account" | "way") { continue; }
                assert!(attributed(&row(&|r| r["there"][key] = bad.clone())).is_err(), "{key} {bad}");
            }
        }
        for (key, bad) in [("role", "admin"), ("by", "local_project"), ("id", "acct-8")] { assert!(attributed(&row(&|r| r["person"][key] = bad.into())).is_err(), "{key}"); }
        for by in ["console", "tag", ""] { assert!(attributed(&row(&|r| r["speaker_by"] = by.into())).is_err(), "{by}"); }
        for key in ["there", "person", "speaker_by"] { let mut row = his.clone(); row.remove(key); assert!(typed_there(&row).is_none() && (key == "person" || attributed(&row).is_err()), "{key}"); }
    }

    #[test]
    fn one_prompt_written_twice_has_one_twin_key() {
        let a = twin_key("2026-12-12T04:26:02.157Z", "please check the made-up proxy");
        assert!(a.is_some());
        assert_eq!(a, twin_key("2026-12-12T04:26:02.157Z", "please check the made-up proxy"), "the same stamp and words");
        assert_ne!(a, twin_key("2026-12-12T04:26:02.158Z", "please check the made-up proxy"), "another millisecond");
        assert_ne!(a, twin_key("2026-12-12T04:26:02.157Z", "please check the made-up proxy!"), "other words");
        assert_eq!(twin_key("", "x"), None, "no stamp proves no twin");
    }

    #[test]
    fn the_record_and_its_sidecars_resolve_under_the_fleet_global_dir() {
        let g = Path::new("/h/.fleet/_global");
        let rec = record_path(g, None, None);
        assert_eq!(rec, Path::new("/h/.fleet/_global/.state/owner-words.jsonl"));
        assert_eq!(record_path(g, Some("  "), None), rec, "a blank setting is the default");
        assert_eq!(acts_path(&rec), Path::new("/h/.fleet/_global/.state/owner-words.directives.jsonl"));
        assert_eq!(withdrawn_path(&rec), Path::new("/h/.fleet/_global/.state/owner-words.withdrawn.jsonl"));
        assert_eq!(record_path(g, Some("{fleet}/w.jsonl"), None), Path::new("/h/.fleet/w.jsonl"));
        assert_eq!(record_path(g, Some("~/w.jsonl"), Some("/home/x/")), Path::new("/home/x/w.jsonl"));
        assert_eq!(acts_path(Path::new("/r/words")), Path::new("/r/words.directives.jsonl"));
    }

    #[test]
    fn a_message_no_model_answered_is_unread() {
        let global = std::env::temp_dir().join(format!("second-time-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record = record_path(&global, None, None);
        std::fs::write(&record, "12345\n").unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let day = "2026-12-22";
        assert!(ReadState::unread(&global, day, now).unwrap().contains("read yet"), "no pass is not a zero");
        let mut state = ReadState { record: record.to_string_lossy().into_owned(), offset: 6, ..ReadState::default() };
        state.save(&global).unwrap();
        assert_eq!(ReadState::load(&global).unwrap(), Some(state.clone()));
        assert_eq!(ReadState::unread(&global, day, now), None, "every message read");
        state.offset = 0;
        state.save(&global).unwrap();
        assert_eq!(ReadState::unread(&global, day, now), None, "words just written wait their turn");
        assert!(ReadState::unread(&global, day, now + 3600.0).is_some(), "words nobody read in an hour");
        state.why = "no route answered".into();
        state.save(&global).unwrap();
        assert_eq!(ReadState::unread(&global, day, now).as_deref(), Some("no route answered"));
        state = ReadState { offset: 6, unread_days: BTreeMap::from([(day.to_owned(), 1)]), why: String::new(), ..state };
        state.save(&global).unwrap();
        assert!(ReadState::unread(&global, day, now).is_some(), "a passed message is unread on its day");
        assert_eq!(ReadState::unread(&global, "2026-12-23", now), None, "and only on its day");
        let _ = std::fs::remove_dir_all(&global);
    }
}
