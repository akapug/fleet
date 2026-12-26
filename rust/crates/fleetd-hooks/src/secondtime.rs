//! WIRED INTO THE AFTLOG: the same judge ([`crate::aftlog::AftlogJudge`]) over the same route list, `inject.aftlog_model`,
//! on the same slow after-work lane, so no answer of a hook ever waits on the model and his words reach no model they do
//! not already reach. The aftlog's other-family rule does not apply: nobody's work is judged here, only what he said.
//!
//! His messages come from the one record of his words (`quote_check.record_file`), read past a byte cursor kept in
//! [`fleetd_infra::ownerwords::ReadState`]. The cursor moves only past a message the model answered, so an unanswered one
//! is asked again and the board reads unread, never 0; a yes already given to it is kept, not asked
//! again. A message the model answered badly [`TRIES`] times is passed and counted unread for its day. The first pass starts at the record's end: old messages are not read back.
//!
//! A message he typed into a seat `inject.local_readers_only` names (crate::localread) is read by a local route or by none,
//! is quoted on no row, and is shown beside another seat's message only while every route is local.
//!
//! Words choose only WHICH earlier messages the model is shown ([`earlier_for`]); they decide nothing. The model must copy
//! his words that say so, and an answer whose words are not in the message is a no.
//!
//! Rollback: `repeat.enabled` false.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::powercompact::{answers, Step, TurnWatch};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::filecache::{hold_newest, AppendLogCache, FileStamp};
use fleetd_infra::fs::{open_no_follow, read_regular};
use fleetd_infra::lines::Lines;
use fleetd_infra::ownerwords::ReadState;
use fleetd_tasks::secondtime::{How, Landed, Matter, Said};
use serde_json::{json, Value};

pub const ENABLED_KEY: &str = "repeat.enabled";
pub const ALIGNMENT_MODEL_KEY: &str = "repeat.alignment_model";
/// Optional path to the private coded examples file or directory (`learn.json` + optional `barred.txt`) for the v2 step-in judge.
pub const ALIGNMENT_EXAMPLES_KEY: &str = "repeat.alignment_examples";
/// Seats or families skipped by the second-time reader (recorded by time only; never read by any model or shown as context).
pub const SKIP_SEATS_KEY: &str = "repeat.skip_seats";
/// Messages one pass reads, so a backlog never holds the slow lane for long; the next Stop takes the next ones.
const PER_PASS: usize = 3;
/// Unusable answers to one message before it is passed and counted unread.
const TRIES: u64 = 3;
/// After no route answered, the next ask waits this long.
const RETRY_S: f64 = 300.0;
const RECENT: usize = 30;
const ALIKE: usize = 20;
const EARLIER_CHARS: usize = 260;
const AGENT_TAIL_CHARS: usize = 1200;
const NEW_CHARS: usize = 3000;
const MATTERS_MAX: usize = 60;
/// Open tasks and open directives the reader is shown beside the open repeats, the most alike first.
const TASKS_ALIKE: usize = 20;
const DIRECTIVES_ALIKE: usize = 12;
const MECHANISMS_ALIKE: usize = 12;
const LISTED_CHARS: usize = 200;
/// How far past an earlier message's transcript line a reading looks for its answer: a pair is told within it, never past it.
/// A pair is not thrown apart for spanning a long stretch of work: the answer is looked for beside the message it answers.
const LOOK_BYTES: u64 = 8 << 20;
pub const ROWS_KEY: &str = "repeat.rows_per_day";
/// Who writes the rows.
pub const BY: &str = "second-time";
/// The carry's own rule of what answers a message of his, read here so one ask and two are told the same way.
const REPLY_CHARS: &str = "carry.check_reply_chars";

pub const QUESTION: &str = "You read one new message that a person, the owner, typed to an AI agent, and some of his earlier messages. \
Decide one thing: does he himself say, in the new message, that this came up before? That means he says he already asked for it, \
already decided it, already had it built or working, or that the same thing has gone wrong before (\"we had this\", \"I already \
asked\", \"I thought we fixed that\", \"it did that again\", \"why didn't we keep that\", \"we have tried many times\").

It is NOT that when: a word like \"again\", \"still\", \"already\", \"before\" or \"times\" is used in passing; he gives a new task, a \
fact, a question, praise or a status; he asks to run or retry something again; he only recalls a number, a place or an \
event as background (which cable, which machine, what happened today), or clears up a mix-up; the words are \
ones he quotes from someone else (often between \" marks at the start); the message is not his at all but a note from one \
agent to another (it opens with \"From\" and an agent's name, or speaks of \"the owner\" or \"your lead\"); or you merely notice that \
an earlier message is about the same subject and he does not say so.

Answer with one JSON line:
{\"before\": true or false, \"words\": \"the exact words from the new message in which he says so, copied letter for letter, or \
empty\", \"subject\": \"what came up before, in at most 12 plain words, or empty\", \"earlier\": \"the 8-character id of the earlier \
message where it came up, or empty if none listed is the same matter\"}";

pub const STEP_IN_CORRECTIONS: &[(&str, &str); 12] = &[
    ("H", "did not look up what was built or decided before"),
    ("P", "too slow, or machines or places stand idle"),
    ("D", "a check, limit or permission is too tight"),
    ("C", "cured one case instead of the class, or aimed too low"),
    ("M", "wrong agent or model, or the lead did the work itself"),
    ("X", "left something unfinished or switched off"),
    ("U", "stated something without checking it"),
    ("W", "asked him, or left him the work"),
    ("A", "built something that nobody uses"),
    ("T", "old names, or wrong times or time zones"),
    ("G", "read more into his words than he said"),
    ("E", "a wasteful method"),
];

pub const STEP_IN_SYSTEM: &str = "You mark one message that a person, the owner, typed to an AI agent. You get the agent's last words before it, \
the message, and up to five earlier messages of his.\n\
step_in: true when he steps in on the agent's work: he corrects what it said or did, repeats something he had to \
say before, or asks whether something was really done. false for a new task, his own new idea or fact, a change \
of his mind, an answer, praise, a status or a plain question.\n\
kind: only when step_in is true, the ONE letter that fits best:\n\
H = did not look up what was built or decided before\n\
P = too slow, or machines or places stand idle\n\
D = a check, limit or permission is too tight\n\
C = cured one case instead of the class, or aimed too low\n\
M = wrong agent or model, or the lead did the work itself\n\
X = left something unfinished or switched off\n\
U = stated something without checking it\n\
W = asked him, or left him the work\n\
A = built something that nobody uses\n\
T = old names, or wrong times or time zones\n\
G = read more into his words than he said\n\
E = a wasteful method\n\
again: the number of the earlier message that says the same thing he says now, or 0 if none does. The same \
subject alone is not the same thing.\n\
Answer with one JSON line and nothing else: {\"step_in\": true or false, \"kind\": \"letter or empty\", \"again\": 0}";

const STEP_IN_EXAMPLES_LEAD: &str = "\nExamples marked by a person who read them all:\n";
const STEP_IN_PER_KIND: usize = 3;
const STEP_IN_EARLIER_MAX: usize = 5;
const STEP_IN_TAIL_CHARS: usize = 600;
const STEP_IN_SHOT_TAIL_CHARS: usize = 200;
const STEP_IN_SHOT_TEXT_CHARS: usize = 300;
const STEP_IN_MAX_TOKENS: u64 = 80;
const STEP_IN_HTTP_TIMEOUT_S: u64 = 120;
const TAIL_SCAN_BYTES: u64 = 256 << 10;

pub const KIND_NOT_JUDGED: &str = "kind not judged";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alignment {
    pub corrects_agent: bool,
    pub already_agreed: bool,
    pub kind: Option<String>,
    pub earlier_id: Option<String>,
}

/// One message of the owner's record.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: String,
    pub at: String,
    /// His own words: a pasted block is somebody else's and is left out.
    pub words: String,
    /// The record's byte offset just past this row.
    pub end: u64,
    /// A DM he typed in the console, or his words to a seat only a local model may read: read, and never quoted on a row.
    pub private: bool,
    /// Where the session transcript holds this message, as (file, byte offset): what tells one ask from two ([`answered`]).
    pub place: Option<(String, u64)>,
}

/// One parsed non-tag owner row retained across incremental `secondtime::Reader::pass` scans,
/// before `withdrawn` filtering so later withdrawals apply without re-reading `owner-words.jsonl`.
#[derive(Clone)]
struct ParsedOwnerRow {
    id: String,
    at: String,
    words: String,
    end: u64,
    private: bool,
    place: Option<(String, u64)>,
    seat: Option<String>,
    session: Option<String>,
}

#[derive(Clone, Default)]
struct RecordCacheState {
    rows: Arc<Vec<ParsedOwnerRow>>,
    whole: u64,
}

const RECORD_CACHE_CAP: usize = 8;

fn record_cache() -> &'static AppendLogCache<RecordCacheState> {
    static CACHE: OnceLock<AppendLogCache<RecordCacheState>> = OnceLock::new();
    CACHE.get_or_init(|| AppendLogCache::new(RECORD_CACHE_CAP))
}

fn parse_owner_rows_into(chunk: &[u8], base: u64, out: &mut Vec<ParsedOwnerRow>) -> u64 {
    let mut at = 0usize;
    while let Some(n) = chunk[at..].iter().position(|b| *b == b'\n') {
        let raw = &chunk[at..at + n];
        at += n + 1;
        let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(raw) else { continue };
        let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        if text("id").is_empty() || text("at").is_empty() || text("speaker_by") == "tag" {
            continue;
        }
        let words = fleetd_infra::ownerwords::strip_pasted(text("text")).split_whitespace().collect::<Vec<_>>().join(" ");
        if words.is_empty() { continue; }
        let place = row.get("place").and_then(Value::as_object).and_then(|place| {
            let (file, offset) = (place.get("file").and_then(Value::as_str)?, place.get("offset").and_then(Value::as_u64)?);
            Some((file.to_owned(), offset))
        });
        let opt = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        out.push(ParsedOwnerRow {
            id: text("id").to_owned(),
            at: text("at").to_owned(),
            words,
            end: base + at as u64,
            private: fleetd_infra::ownerwords::private(&row),
            place,
            seat: opt("seat"),
            session: opt("session"),
        });
    }
    base + at as u64
}

/// Incrementally read and parse `owner-words.jsonl` using [`AppendLogCache`]: cold pass reads from byte 0 once,
/// while subsequent appends read only the newly appended bytes past `whole`.
fn load_record_rows(record: &Path) -> Result<RecordCacheState, String> {
    let cache = record_cache();
    if let Some(state) = cache.settled_hit(record) {
        return Ok(state);
    }
    let err = |e: std::io::Error| format!("the owner's record does not read: {e}");
    let mut file = open_no_follow(record, std::fs::OpenOptions::new().read(true), true).map_err(err)?;
    let meta = file.metadata().map_err(err)?;
    if !meta.file_type().is_file() {
        return Err("the owner's record does not read: not a regular file".into());
    }
    let post_stamp = FileStamp::from_meta(&meta);
    let (mut state, read_to) = match cache.resume_or_hit(record, &mut file, post_stamp) {
        Ok(state) => return Ok(state),
        Err(pair) => pair,
    };
    let delta_len = post_stamp.len.saturating_sub(read_to);
    let mut buf = Vec::with_capacity(usize::try_from(delta_len).unwrap_or(0));
    file.seek(SeekFrom::Start(read_to)).map_err(err)?;
    (&mut file).take(delta_len).read_to_end(&mut buf).map_err(err)?;
    let whole = parse_owner_rows_into(&buf, read_to, Arc::make_mut(&mut state.rows));
    state.whole = whole;
    if whole > 0 {
        cache.store(record, &mut file, post_stamp, whole, state.clone());
    }
    Ok(state)
}

/// Each row of the record that is his, as (the row, his own words in it, the byte offset just past it).
fn his_rows(record: &[u8], withdrawn: &BTreeSet<String>) -> Vec<(serde_json::Map<String, Value>, String, u64)> {
    let (mut out, mut at) = (Vec::new(), 0usize);
    while let Some(n) = record[at..].iter().position(|b| *b == b'\n') {
        let raw = &record[at..at + n];
        at += n + 1;
        let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(raw) else { continue };
        let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        if text("id").is_empty() || text("at").is_empty() || withdrawn.contains(text("id")) || text("speaker_by") == "tag" {
            continue;
        }
        let words = fleetd_infra::ownerwords::strip_pasted(text("text")).split_whitespace().collect::<Vec<_>>().join(" ");
        if !words.is_empty() { out.push((row, words, at as u64)); }
    }
    out
}

/// His messages in the record's bytes, oldest first, each text once (a message sent to several seats is one message; the
/// copy's row is passed). A row tagged with another speaker's name is not his; `withdrawn` ids are left out.
pub fn messages(record: &[u8], withdrawn: &BTreeSet<String>) -> Vec<Message> {
    let mut seen = BTreeSet::new();
    his_rows(record, withdrawn).into_iter().filter(|(_, words, _)| seen.insert(words.clone())).map(|(row, words, end)| {
        let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let place = row.get("place").and_then(Value::as_object).and_then(|place| {
            let (file, offset) = (place.get("file").and_then(Value::as_str)?, place.get("offset").and_then(Value::as_u64)?);
            Some((file.to_owned(), offset))
        });
        Message { id: text("id"), at: text("at"), words, end, private: fleetd_infra::ownerwords::private(&row), place }
    }).collect()
}

/// Whether the seat had finished answering `earlier` by the time `new` arrived: a main-thread text of
/// `carry.check_reply_chars` or more that ends its turn ([`answers`]), read off the transcript both messages name, within
/// the bytes between them. Only what the transcript shows counts: no reading of it, a line past the bound, or an earlier
/// message that names no transcript leaves the message unanswered, and the pair one ask.
fn answered(earlier: &Message, new: &Message, reply_chars: usize) -> bool {
    let Some((file, at)) = &earlier.place else { return false };
    let Some((to_file, to)) = &new.place else { return false };
    if to_file != file || *to <= *at { return false; }
    let Ok(file) = fleetd_infra::transcript::open(file) else { return false };
    let Ok(mut lines) = Lines::from_offset(file, *at) else { return false };
    // The line at the offset is the message itself: what follows it is the seat's work on it.
    if lines.skip_line().is_err() { return false; }
    // How far past his message the reading goes: the pair's own span, or the bound, whichever comes first.
    let until = (*to).min(at.saturating_add(LOOK_BYTES));
    let mut watch = TurnWatch::default();
    while lines.offset() < until {
        let Ok(Some(line)) = lines.next_line() else { return false };
        let Ok(line) = std::str::from_utf8(line.bytes()) else { return false };
        match watch.step(line) {
            // A new prompt: the turn the message started ended without a text that answers.
            Some(Step::Prompt) => return false,
            Some(Step::Said { chars, last, .. }) if answers(chars, last, reply_chars) => return true,
            _ => {}
        }
    }
    false
}

fn terms(words: &str) -> BTreeSet<String> {
    words.to_lowercase().split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')))
        .filter(|w| w.len() >= 3).map(str::to_owned).collect()
}

/// The `max` of `docs` sharing the most rare words with `query`, best first (a tie: the later one). It chooses what the model is
/// shown, never what is true.
fn alike(query: &BTreeSet<String>, docs: &[BTreeSet<String>], df: &HashMap<String, usize>, total: usize, max: usize) -> Vec<usize> {
    // A word is rare when under a twentieth of the texts hold it; a short record is counted as a hundred texts.
    let total = total.max(100) as f64;
    let mut scored: Vec<(f64, usize)> = docs.iter().enumerate().filter_map(|(j, doc)| {
        let shared: f64 = query.intersection(doc).filter_map(|w| df.get(w)).map(|df| *df as f64)
            .filter(|df| *df < total / 20.0).map(|df| (total / df).ln()).sum();
        (shared > 0.0).then(|| (shared / (20.0 + doc.len() as f64).sqrt(), j))
    }).collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    scored.into_iter().take(max).map(|(_, j)| j).collect()
}

fn frequencies(docs: &[BTreeSet<String>]) -> HashMap<String, usize> {
    let mut df = HashMap::new();
    for w in docs.iter().flatten() { *df.entry(w.clone()).or_insert(0) += 1; }
    df
}

/// The (name, text) pairs most like `query`, best first.
fn alike_named<'a>(query: &str, docs: &'a [(String, String)], max: usize) -> Vec<&'a (String, String)> {
    let held: Vec<BTreeSet<String>> = docs.iter().map(|(name, text)| terms(&format!("{} {text}", name.replace(['.', '_'], " ")))).collect();
    alike(&terms(query), &held, &frequencies(&held), held.len(), max).into_iter().map(|j| &docs[j]).collect()
}

/// Every message's terms and how many messages hold each: what picks the earlier messages a reading is shown.
pub struct Shelf<'a> {
    pub all: &'a [Message],
    terms: Vec<BTreeSet<String>>,
    df: HashMap<String, usize>,
    /// The messages only a local model may read, and whether a hosted route is named beside the local ones.
    kept: BTreeSet<usize>,
    /// The messages skipped by `repeat.skip_seats`: never shown as context for any message.
    skipped: BTreeSet<usize>,
    hosted: bool,
}

impl<'a> Shelf<'a> {
    pub fn new(all: &'a [Message]) -> Self {
        let terms: Vec<BTreeSet<String>> = all.iter().map(|m| terms(&m.words)).collect();
        let df = frequencies(&terms);
        Shelf { all, terms, df, kept: BTreeSet::new(), skipped: BTreeSet::new(), hosted: false }
    }

    /// Whether a reading of message `n` may be shown message `j`: skipped messages are never shown; another's reading can go
    /// to a hosted route.
    fn may_show(&self, n: usize, j: usize) -> bool {
        !self.skipped.contains(&j) && (!self.hosted || !self.kept.contains(&j) || self.kept.contains(&n))
    }

    /// The messages before `n` a reading is shown, oldest first: the newest [`RECENT`], and the [`ALIKE`] older ones that share
    /// the most rare words with it.
    pub fn earlier_for(&self, n: usize) -> Vec<&'a Message> {
        let recent = n.saturating_sub(RECENT);
        let mut picked = alike(&self.terms[n], &self.terms[..recent], &self.df, self.all.len(), ALIKE);
        picked.sort_unstable();
        picked.extend(recent..n);
        picked.into_iter().filter(|j| self.may_show(n, *j)).map(|j| &self.all[j]).collect()
    }

    /// The messages before `n` whose id is in `open`, the most alike first.
    fn directives_for(&self, n: usize, open: &BTreeSet<String>) -> Vec<&'a Message> {
        let held: Vec<usize> = (0..n).filter(|j| open.contains(&self.all[*j].id) && self.may_show(n, *j)).collect();
        let docs: Vec<BTreeSet<String>> = held.iter().map(|j| self.terms[*j].clone()).collect();
        alike(&self.terms[n], &docs, &self.df, self.all.len(), DIRECTIVES_ALIKE).into_iter().map(|j| &self.all[held[j]]).collect()
    }

    /// Up to 5 earlier messages sharing the most rare words with `n`, best first (v2 step-in judge `candidates`).
    pub fn step_in_earlier_for(&self, n: usize) -> Vec<&'a Message> {
        let held: Vec<usize> = (0..n).filter(|j| self.may_show(n, *j)).collect();
        let docs: Vec<BTreeSet<String>> = held.iter().map(|j| self.terms[*j].clone()).collect();
        let df = frequencies(&docs);
        alike(&self.terms[n], &docs, &df, docs.len(), STEP_IN_EARLIER_MAX).into_iter().map(|j| &self.all[held[j]]).collect()
    }
}

fn clip(words: &str, max: usize) -> String {
    let n = words.chars().count();
    if n <= max { return words.to_owned(); }
    let head: String = words.chars().take(max * 2 / 3).collect();
    let tail: String = words.chars().skip(n - max / 3).collect();
    format!("{head} [...] {tail}")
}

/// Exact Python `judge.py::clip(s, n)` (`s[:n*2//3] + " [...] " + s[-n//3:]`): Python floor-divides `-n // 3`,
/// keeping `n.div_ceil(3)` trailing characters.
fn clip_judge(words: &str, max: usize) -> String {
    let n = words.chars().count();
    if n <= max { return words.to_owned(); }
    let head: String = words.chars().take(max * 2 / 3).collect();
    let tail_len = max.div_ceil(3);
    let tail: String = words.chars().skip(n - tail_len).collect();
    format!("{head} [...] {tail}")
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn minute(at: &str) -> String {
    at.chars().take(16).collect()
}

/// The question about one message, whole, without the agent's last text.
pub fn build_prompt(new: &Message, earlier: &[&Message]) -> String {
    build_prompt_with_tail(new, None, earlier)
}

/// The question about one message, including the agent's last text before his sentence when known.
/// When `tail` is None or empty, the output is byte-for-byte identical to [`build_prompt`].
pub fn build_prompt_with_tail(new: &Message, tail: Option<&str>, earlier: &[&Message]) -> String {
    let mut out = format!("{QUESTION}\n\nEARLIER MESSAGES (oldest first):\n");
    for m in earlier {
        out.push_str(&format!("[{}] {} {}\n", short(&m.id), minute(&m.at), clip(&m.words, EARLIER_CHARS)));
    }
    if let Some(tail) = tail.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!(
            "\nAGENT'S LAST TEXT BEFORE HIS MESSAGE (if the matter he mentions stands here and he is only answering, agreeing with, \
            or building on what the agent just told him — without saying he had already asked for it, already decided it, or seen \
            it go wrong before — he is answering, not repeating; answer \"before\": false):\n{}\n",
            clip(tail, AGENT_TAIL_CHARS)
        ));
    }
    out.push_str(&format!("\nTHE NEW MESSAGE ({}):\n{}\n\nAnswer with the one JSON line only.", minute(&new.at), clip(&new.words, NEW_CHARS)));
    out
}

struct ExampleRow {
    text: String,
    tail: Option<String>,
    k: String,
    hash: String,
}

fn format_shot(row: &ExampleRow) -> String {
    let is_step = STEP_IN_CORRECTIONS.iter().any(|(k, _)| *k == row.k);
    let kind = if is_step { row.k.as_str() } else { "" };
    let tail = row.tail.as_deref().filter(|s| !s.is_empty()).unwrap_or("unknown");
    let text = row.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mark = fleetd_infra::pyjson::dumps_spaced(&fleetd_infra::pyjson::PyJson::obj([
        ("step_in", fleetd_infra::pyjson::PyJson::Bool(is_step)),
        ("kind", fleetd_infra::pyjson::PyJson::str(kind)),
    ]));
    format!(
        "AGENT: {}\nHIM: {}\nMARK: {mark}\n",
        clip_judge(tail, STEP_IN_SHOT_TAIL_CHARS),
        clip_judge(&text, STEP_IN_SHOT_TEXT_CHARS),
    )
}

fn load_barred_regex(path: &Path) -> Result<Option<fleetd_infra::regex::Regex>, ()> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let raw = String::from_utf8(bytes).map_err(|_| ())?;
    let pat = raw.trim();
    let pattern = if pat.is_empty() { "." } else { pat };
    fleetd_infra::regex::python(&format!("(?i){pattern}")).map(Some).map_err(|_| ())
}

fn row_barred(row: &serde_json::Map<String, Value>, barred: Option<&fleetd_infra::regex::Regex>, skip_seats: &[String]) -> bool {
    let str_field = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let place_file = row.get("place").and_then(|p| p.get("file")).and_then(Value::as_str).filter(|s| !s.is_empty());
    let fields = [str_field("seat"), str_field("who"), place_file];
    if let Some(rx) = barred {
        if fields.into_iter().flatten().any(|v| rx.is_match(v)) {
            return true;
        }
    }
    !skip_seats.is_empty()
        && [str_field("seat"), str_field("who")]
            .into_iter()
            .flatten()
            .any(|v| fleetd_infra::localread::names(skip_seats, v))
}

type StepInSystemCacheEntry = (PathBuf, FileStamp, Option<FileStamp>, Vec<String>, String);

const STEP_IN_SYSTEM_CACHE_CAP: usize = 8;

fn step_in_system_cache() -> &'static Mutex<Vec<StepInSystemCacheEntry>> {
    static CACHE: OnceLock<Mutex<Vec<StepInSystemCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn settled_optional_stamp(path: Option<&Path>) -> Option<Option<FileStamp>> {
    let Some(p) = path else { return Some(None) };
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_file() => {
            let s = FileStamp::from_meta(&m);
            s.settled().then_some(Some(s))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        _ => None,
    }
}

/// Build the v2 step-in judge system prompt: `STEP_IN_SYSTEM`, plus `fixed_shots` from `examples_path`
/// (`learn.json` inside a directory, or a direct JSON file, respecting sibling `barred.txt` and `skip_seats`).
/// Missing, empty, or unreadable examples paths degrade cleanly to bare `STEP_IN_SYSTEM`.
pub fn build_step_in_system(examples_path: Option<&Path>, skip_seats: &[String]) -> String {
    let Some(path) = examples_path else { return STEP_IN_SYSTEM.to_owned() };
    let (learn_path, barred_path) = if path.is_dir() {
        (path.join("learn.json"), Some(path.join("barred.txt")))
    } else {
        (path.to_path_buf(), path.parent().map(|p| p.join("barred.txt")))
    };
    let settled_key = FileStamp::of_file(&learn_path)
        .filter(FileStamp::settled)
        .and_then(|ls| settled_optional_stamp(barred_path.as_deref()).map(|bs| (ls, bs)));
    if let Some((learn_stamp, barred_stamp)) = settled_key {
        if let Ok(held) = step_in_system_cache().lock() {
            if let Some((_, _, _, _, cached)) = held.iter().find(|(p, ls, bs, ss, _)| {
                p == &learn_path && *ls == learn_stamp && *bs == barred_stamp && ss.as_slice() == skip_seats
            }) {
                return cached.clone();
            }
        }
    }
    let out = build_step_in_system_uncached(&learn_path, barred_path.as_deref(), skip_seats);
    if let Some((learn_stamp, barred_stamp)) = settled_key {
        let post_ok = FileStamp::of_file(&learn_path) == Some(learn_stamp)
            && settled_optional_stamp(barred_path.as_deref()) == Some(barred_stamp);
        if post_ok {
            if let Ok(mut held) = step_in_system_cache().lock() {
                hold_newest(
                    &mut held,
                    STEP_IN_SYSTEM_CACHE_CAP,
                    (learn_path, learn_stamp, barred_stamp, skip_seats.to_vec(), out.clone()),
                    |a, b| a.0 == b.0 && a.3 == b.3,
                );
            }
        }
    }
    out
}

fn build_step_in_system_uncached(learn_path: &Path, barred_path: Option<&Path>, skip_seats: &[String]) -> String {
    // Fail closed if barred.txt exists beside learn.json but cannot be read or compiled as a regex.
    let barred = match barred_path {
        Some(bp) => match load_barred_regex(bp) {
            Ok(rx) => rx,
            Err(()) => return STEP_IN_SYSTEM.to_owned(),
        },
        None => None,
    };
    let Ok(bytes) = read_regular(learn_path) else { return STEP_IN_SYSTEM.to_owned() };
    let Ok(Value::Array(raw_rows)) = serde_json::from_slice::<Value>(&bytes) else { return STEP_IN_SYSTEM.to_owned() };
    let mut ordered: Vec<ExampleRow> = raw_rows
        .into_iter()
        .filter_map(|v| {
            let Value::Object(obj) = v else { return None };
            if row_barred(&obj, barred.as_ref(), skip_seats) {
                return None;
            }
            let id = obj.get("id").and_then(Value::as_str)?;
            let text = obj.get("text").and_then(Value::as_str)?.to_owned();
            let k = obj.get("k").and_then(Value::as_str)?.to_owned();
            if id.is_empty() || text.is_empty() {
                return None;
            }
            let tail = obj.get("tail").and_then(Value::as_str).map(str::to_owned);
            let hash = sha256_hex(id.as_bytes());
            Some(ExampleRow { text, tail, k, hash })
        })
        .collect();
    if ordered.is_empty() {
        return STEP_IN_SYSTEM.to_owned();
    }
    ordered.sort_by(|a, b| a.hash.cmp(&b.hash));
    let mut picked: Vec<&ExampleRow> = Vec::new();
    for (letter, _) in STEP_IN_CORRECTIONS {
        picked.extend(ordered.iter().filter(|r| r.k == *letter).take(STEP_IN_PER_KIND));
    }
    picked.extend(
        ordered
            .iter()
            .filter(|r| !STEP_IN_CORRECTIONS.iter().any(|(k, _)| *k == r.k))
            .take(3 * STEP_IN_PER_KIND),
    );
    if picked.is_empty() {
        return STEP_IN_SYSTEM.to_owned();
    }
    picked.sort_by(|a, b| a.hash.cmp(&b.hash));
    let shots: String = picked.into_iter().map(format_shot).collect();
    format!("{STEP_IN_SYSTEM}{STEP_IN_EXAMPLES_LEAD}{shots}")
}

/// The agent's last assistant text before `new` in its session transcript, if `new.place` names a readable transcript.
pub fn agent_tail(new: &Message) -> Option<String> {
    let (file_path, offset) = new.place.as_ref()?;
    if *offset == 0 {
        return None;
    }
    let mut file = fleetd_infra::transcript::open(file_path).ok()?;
    let start = offset.saturating_sub(TAIL_SCAN_BYTES);
    let len = (*offset - start) as usize;
    if file.seek(SeekFrom::Start(start)).is_err() {
        return None;
    }
    let mut buf = vec![0u8; len];
    let mut read = 0usize;
    while read < len {
        match file.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    buf.truncate(read);
    let slice = if start > 0 {
        let nl = buf.iter().position(|b| *b == b'\n')?;
        &buf[nl + 1..]
    } else {
        &buf[..]
    };
    for raw in slice.rsplit(|b| *b == b'\n') {
        let Ok(line) = std::str::from_utf8(raw) else { continue };
        let line = line.trim();
        if line.is_empty() { continue; }
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else { continue };
        if rec.get("type").and_then(Value::as_str) != Some("assistant")
            || rec.get("isSidechain").is_some_and(crate::facts::truthy)
        {
            continue;
        }
        let content = rec.get("message").and_then(|m| m.get("content"));
        let joined = match content {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

pub fn build_step_in_user_prompt(new: &Message, tail: Option<&str>, earlier: &[&Message]) -> String {
    let tail = tail.filter(|s| !s.is_empty()).unwrap_or("unknown");
    let mut listed = String::new();
    for (i, m) in earlier.iter().enumerate() {
        listed.push_str(&format!("{}. {}\n", i + 1, clip_judge(&m.words, EARLIER_CHARS)));
    }
    if listed.is_empty() {
        listed.push_str("none\n");
    }
    format!(
        "AGENT'S LAST WORDS:\n{}\n\nHIS EARLIER MESSAGES:\n{}\nTHE NEW MESSAGE:\n{}",
        clip_judge(tail, STEP_IN_TAIL_CHARS),
        listed,
        clip_judge(&new.words, NEW_CHARS),
    )
}

/// Server-reported token usage and wall latency from a direct `/v1/chat/completions` or seat-proxy `/v1/messages`
/// step-in judge call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepInUsage {
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub wall_ms: u64,
}

impl StepInUsage {
    /// Extract token usage from either an OpenAI `/v1/chat/completions` response (`prompt_tokens`,
    /// `prompt_tokens_details.cached_tokens`, `completion_tokens`, `completion_tokens_details.reasoning_tokens`,
    /// `timings.cache_n`) or an Anthropic `/v1/messages` response (`input_tokens` + `cache_read_input_tokens` +
    /// `cache_creation_input_tokens`, `cache_read_input_tokens`, `output_tokens`).
    pub fn from_response(doc: &Value, wall_ms: u64) -> Self {
        let anthropic_prompt = || {
            let input = doc.pointer("/usage/input_tokens").and_then(Value::as_u64);
            let cache_read = doc.pointer("/usage/cache_read_input_tokens").and_then(Value::as_u64);
            let cache_create = doc.pointer("/usage/cache_creation_input_tokens").and_then(Value::as_u64);
            (input.is_some() || cache_read.is_some() || cache_create.is_some())
                .then(|| input.unwrap_or(0) + cache_read.unwrap_or(0) + cache_create.unwrap_or(0))
        };
        let prompt_tokens = doc
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .or_else(anthropic_prompt);
        let cached_tokens = doc
            .pointer("/usage/prompt_tokens_details/cached_tokens")
            .or_else(|| doc.pointer("/usage/cache_read_input_tokens"))
            .or_else(|| doc.pointer("/usage/cached_tokens"))
            .or_else(|| doc.pointer("/usage/prompt_cache_hit_tokens"))
            .or_else(|| doc.pointer("/timings/cache_n"))
            .and_then(Value::as_u64);
        let completion_tokens = doc
            .pointer("/usage/completion_tokens")
            .or_else(|| doc.pointer("/usage/output_tokens"))
            .and_then(Value::as_u64);
        let reasoning_tokens = doc
            .pointer("/usage/completion_tokens_details/reasoning_tokens")
            .or_else(|| doc.pointer("/usage/thinking_tokens"))
            .and_then(Value::as_u64);
        Self {
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            reasoning_tokens,
            wall_ms,
        }
    }

    fn as_json(&self) -> Value {
        json!({
            "prompt_tokens": self.prompt_tokens,
            "cached_tokens": self.cached_tokens,
            "completion_tokens": self.completion_tokens,
            "reasoning_tokens": self.reasoning_tokens,
            "wall_ms": self.wall_ms,
        })
    }
}

/// Optional structured step-in judge seam bound by the front's composition:
/// `(route, system, user, max_tokens) -> Ok((text, Some(usage)))` for `seat:<seat>:<model>` / `router[:model]`
/// routes routed through the seat's local proxy.
pub type AlignmentJudgeFn =
    dyn Fn(&str, &str, &str, u64) -> Result<(String, Option<StepInUsage>), String> + Send + Sync;
pub type AlignmentJudge = std::sync::Arc<AlignmentJudgeFn>;

/// The exact OpenAI chat completions payload for the measured v2 step-in judge (temperature 0, thinking off across all
/// OpenAI-compatible/vLLM/llama.cpp/SGLang engines).
pub fn step_in_request_body(model: &str, system: &str, user: &str) -> Value {
    json!({
        "model": model,
        "temperature": 0.0,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
        "max_tokens": STEP_IN_MAX_TOKENS,
        "enable_thinking": false,
        "reasoning_effort": "none",
        "thinking_token_budget": 0,
        "chat_template_kwargs": {"enable_thinking": false},
    })
}

/// Parse the v2 step-in judge answer (`judge.py::parse`): takes the last `{...}` JSON object carrying a boolean
/// `step_in`, requires a valid single-letter `kind` from `STEP_IN_CORRECTIONS` when `step_in` is true, and maps
/// `step_in` -> `corrects_agent` and 1-based `again` -> `earlier_id` / `already_agreed`. Sets `kind` to
/// [`KIND_NOT_JUDGED`] on step-ins (`None` on non-step-ins) so automated daily rows explicitly say that 12-way
/// kinds stay with a stronger reader rather than silently emitting `null` or unvalidated guesses.
pub fn parse_alignment(answer: &str, earlier: &[&Message]) -> Option<Alignment> {
    for (pos, _) in answer.rmatch_indices('{') {
        let mut stream = serde_json::Deserializer::from_str(&answer[pos..]).into_iter::<Value>();
        let Some(Ok(Value::Object(doc))) = stream.next() else { continue };
        let Some(step) = doc.get("step_in").and_then(Value::as_bool) else { continue };
        let kind_letter: String = doc
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase()
            .chars()
            .take(1)
            .collect();
        if step && !STEP_IN_CORRECTIONS.iter().any(|(k, _)| *k == kind_letter) {
            continue;
        }
        let again = match doc.get("again") {
            None | Some(Value::Null) => 0i64,
            Some(Value::Number(n)) => match n.as_i64() {
                Some(v) => v,
                None => continue,
            },
            Some(Value::String(s)) if s.trim().is_empty() => 0i64,
            Some(Value::String(s)) => match s.trim().parse::<i64>() {
                Ok(v) => v,
                Err(_) => continue,
            },
            Some(_) => continue,
        };
        if !step {
            return Some(Alignment { corrects_agent: false, already_agreed: false, kind: None, earlier_id: None });
        }
        let earlier_id = usize::try_from(again)
            .ok()
            .and_then(|idx| idx.checked_sub(1))
            .and_then(|idx| earlier.get(idx))
            .map(|m| m.id.clone());
        return Some(Alignment {
            corrects_agent: true,
            already_agreed: earlier_id.is_some(),
            kind: Some(KIND_NOT_JUDGED.to_owned()),
            earlier_id,
        });
    }
    None
}

fn ask_step_in_engine(model: &str, base_url: &str, system: &str, user: &str) -> Result<(String, StepInUsage), String> {
    let url = if base_url.ends_with("/v1") {
        format!("{base_url}/chat/completions")
    } else {
        format!("{base_url}/v1/chat/completions")
    };
    let body = step_in_request_body(model, system, user).to_string();
    let started = Instant::now();
    let raw = fleetd_infra::http::post(&url, &body, &[], Duration::from_secs(STEP_IN_HTTP_TIMEOUT_S))
        .map_err(|e| format!("{base_url}: {e}"))?;
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{base_url} answered invalid JSON: {e}"))?;
    if doc.pointer("/choices/0/message").is_none() {
        return Err(format!("{base_url} answered without a chat completion choice"));
    }
    let usage = StepInUsage::from_response(&doc, wall_ms);
    let content = doc
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    Ok((content, usage))
}

fn resolve_examples_path(global: &Path, settings: &BTreeMap<String, Value>) -> Option<PathBuf> {
    let raw = settings
        .get(ALIGNMENT_EXAMPLES_KEY)
        .or_else(|| crate::facts::catalog_default(ALIGNMENT_EXAMPLES_KEY))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let fleet = global.parent().unwrap_or(global);
    let expanded = raw
        .replace("{global}", &global.to_string_lossy())
        .replace("{fleet}", &fleet.to_string_lossy());
    if let Some(rest) = expanded.strip_prefix("~/") {
        if let Some(home) = std::env::var("HOME").ok().filter(|h| !h.is_empty()) {
            return Some(PathBuf::from(format!("{}/{rest}", home.trim_end_matches('/'))));
        }
    }
    Some(PathBuf::from(expanded))
}

fn answer_json(answer: &str, field: &str) -> Option<Value> {
    let has_field = |v: Value| v.as_object().is_some_and(|o| o.contains_key(field)).then_some(v);
    if let (Some(from), Some(to)) = (answer.find('{'), answer.rfind('}')) {
        if let Some(v) = answer.get(from..=to).and_then(|s| serde_json::from_str::<Value>(s).ok()).and_then(has_field) {
            return Some(v);
        }
    }
    for (pos, _) in answer.rmatch_indices('{') {
        let mut stream = serde_json::Deserializer::from_str(&answer[pos..]).into_iter::<Value>();
        if let Some(Ok(v)) = stream.next() {
            if let Some(v) = has_field(v) {
                return Some(v);
            }
        }
    }
    None
}

fn folded(words: &str) -> String {
    words.to_lowercase().chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect::<String>()
        .split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The model's answer about `new`: None when it cannot be used, Some(None) for a no, Some(Some) for a yes. A yes whose words
/// are not in the message is a no; an `earlier` id it was not shown is dropped.
pub fn parse_answer(answer: &str, new: &Message, earlier: &[&Message]) -> Option<Option<Said>> {
    let doc = answer_json(answer, "before")?;
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if !doc.get("before")?.as_bool()? {
        return Some(None);
    }
    let words = folded(&text("words"));
    if words.is_empty() || !folded(&new.words).contains(&words) {
        return Some(None);
    }
    let raw_id = text("earlier");
    let id = raw_id.trim_matches(['[', ']']);
    let found = (id.len() >= 8).then(|| earlier.iter().find(|m| m.id.starts_with(id))).flatten();
    let subject = Some(text("subject")).filter(|s| !s.is_empty()).unwrap_or_else(|| text("words"));
    Some(Some(Said {
        id: new.id.clone(), at: new.at.clone(), words: new.words.clone(), subject,
        earlier: found.map(|m| (m.id.clone(), m.at.clone(), m.words.clone())), same: None, mechanism: String::new(),
    }))
}

const SAME_FORM: &str = "Answer with one JSON line only: {\"same\": \"the id in brackets, or empty if none is the same ask\"}";
const MECHANISM_FORM: &str = "Answer with one JSON line only: {\"mechanism\": \"the name in brackets, or empty if none was built for this\"}";

/// The question after two yeses whose earlier message no open row holds: which open row, or open directive of his, is it?
pub fn matter_prompt(said: &Said, list: &[(String, String)]) -> String {
    let mut out = String::from("The owner says something came up before. Is it one of the things already open on our list? It is the same only when \
the same request was made or the same thing went wrong, so that finishing the one on the list would settle what he says now. The same \
area or the same machine is not enough. If you are not sure, answer empty.\n\nOPEN ON THE LIST:\n");
    for (id, text) in list { out.push_str(&format!("[{id}] {}\n", clip(text, LISTED_CHARS))); }
    out.push_str(&format!("\nWHAT HE SAYS CAME UP BEFORE: {}\nHIS MESSAGE: {}\n", said.subject, clip(&said.words, 600)));
    if let Some((_, _, words)) = &said.earlier { out.push_str(&format!("HIS EARLIER MESSAGE: {}\n", clip(words, 400))); }
    out.push_str(&format!("\n{SAME_FORM}"));
    out
}

/// The question before a new row opens: which running mechanism should have caught it?
pub fn mechanism_prompt(said: &Said, list: &[&(String, String)]) -> String {
    let mut out = String::from("Something the owner already asked for or already saw go wrong came up again. Which one of these running settings or \
rules was built to prevent or catch exactly that? A name that only shares words with it is not one. If you are not sure, answer empty.\n\n");
    for (name, text) in list { out.push_str(&format!("[{name}] {}\n", clip(text, LISTED_CHARS))); }
    out.push_str(&format!("\nWHAT CAME UP AGAIN: {}\nHIS MESSAGE: {}\n\n{MECHANISM_FORM}", said.subject, clip(&said.words, 600)));
    out
}

/// The id or name a list question was answered with, when it is on the list; None for an empty, unknown or unusable one.
pub fn parse_pick<'a>(answer: &str, field: &str, mut listed: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let doc = answer_json(answer, field)?;
    let id = doc.get(field)?.as_str()?.trim().trim_matches(['[', ']']);
    listed.find(|l| *l == id)
}

/// Ask each route in order until one answers. A model that was reached and wrote nothing has answered, unusably: an empty text.
fn ask<'r>(routes: impl Iterator<Item = &'r String>, judge: &dyn Fn(&str, &str) -> Result<String, String>, prompt: &str) -> Result<String, String> {
    let mut misses = Vec::new();
    for route in routes {
        match judge(route, prompt) {
            Ok(answer) => return Ok(answer),
            Err(why) if why.contains(fleetd_infra::ownerwords::NO_TEXT) => return Ok(String::new()),
            Err(why) => misses.push(format!("{route}: {why}")),
        }
    }
    Err(format!("no route answered: {}", misses.join("; ")))
}

/// What a row says in place of a DM's words.
const PRIVATE: &str = "something he said in private";

/// Strip a private message's words, subject and mechanism search before anything shared (a task row or the ledger) is
/// written. Covers both a private new message and a public message whose earlier message is private (its model-summarised
/// subject can carry the DM's topic).
fn redact_private(said: &mut Said, shelf: &Shelf<'_>, n: usize) {
    let earlier_private = said.earlier.as_mut().is_some_and(|e| {
        let private = shelf.all.iter().any(|m| m.id == e.0 && m.private);
        if private {
            e.2 = PRIVATE.into();
        }
        private
    });
    if shelf.all[n].private {
        said.words = PRIVATE.into();
    }
    if shelf.all[n].private || earlier_private {
        said.subject = PRIVATE.into();
        said.mechanism.clear();
    }
}

/// Where a repeat is counted: what is open, and the one write.
pub trait Rows {
    fn matters(&self) -> Result<Vec<Matter>, String>;
    /// The open tasks no repeat was counted on yet, as (id, title).
    fn tasks(&self) -> Result<Vec<(String, String)>, String>;
    fn say(&self, said: &Said, rows_per_day: usize) -> Result<Landed, String>;
}

impl Rows for fleetd_tasks::Tasks {
    fn matters(&self) -> Result<Vec<Matter>, String> { self.second_time_matters() }
    fn tasks(&self) -> Result<Vec<(String, String)>, String> { self.second_time_tasks() }
    fn say(&self, said: &Said, rows_per_day: usize) -> Result<Landed, String> { self.second_time(said, BY, rows_per_day) }
}

/// Whether the reader may read under these settings: its own switch, and a reader the site opted in.
pub fn active(settings: &BTreeMap<String, Value>) -> bool {
    settings.get(ENABLED_KEY).or_else(|| crate::facts::catalog_default(ENABLED_KEY)).and_then(Value::as_bool).unwrap_or(false)
        && !crate::aftlog::Knobs::from_settings(settings).routes.is_empty()
}

/// Whether a pass has anything to do: a new byte in the record and no retry wait running. One stat and one small read.
pub fn due(global_dir: &Path, record: &Path, now: f64) -> bool {
    let len = std::fs::metadata(record).map_or(0, |m| m.len());
    match ReadState::load(global_dir) {
        Ok(Some(state)) => len != state.offset && now >= state.retry_at,
        Ok(None) => len > 0,
        Err(_) => false,
    }
}

/// What one pass reads with.
pub struct Reader<'a> {
    pub global_dir: &'a Path,
    pub record: &'a Path,
    pub now: f64,
    pub settings: &'a BTreeMap<String, Value>,
    /// The loaded rules' ids, the running mechanisms beside the settings.
    pub rules: &'a [String],
    pub judge: &'a dyn Fn(&str, &str) -> Result<String, String>,
    /// Whose words only a local model may read.
    pub local: &'a crate::localread::LocalRead,
    pub rows: &'a dyn Rows,
}

/// One message's reading.
enum Read {
    No,
    Unsure(Said),
    Yes(Said),
    /// No usable answer.
    Unusable,
}

impl Reader<'_> {
    fn routes(&self) -> Vec<String> { crate::aftlog::Knobs::from_settings(self.settings).routes }

    fn alignment_routes(&self) -> Vec<String> {
        let mut routes: Vec<String> = match self.settings.get(ALIGNMENT_MODEL_KEY).or_else(|| crate::facts::catalog_default(ALIGNMENT_MODEL_KEY)) {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect(),
            _ => Vec::new(),
        };
        routes.dedup();
        routes
    }

    fn skip_seats(&self) -> Vec<String> {
        self.settings.get(SKIP_SEATS_KEY).or_else(|| crate::facts::catalog_default(SKIP_SEATS_KEY)).and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// Ask the routes in order; a `kept` message's only those shown local.
    fn ask(&self, kept: bool, prompt: &str) -> Result<String, String> {
        ask(self.routes().iter().filter(|r| !kept || self.local.shown_local(r)), self.judge, prompt)
    }

    /// Ask the alignment routes in order; a `kept` message's only those shown local. Direct engine entries
    /// (`<model>@http://<host:port>[/v1]`) POST the exact v2 chat completions payload with thinking off and return
    /// server-reported usage; `seat:`/`router:` routes use `alignment_judge` when bound so they send the v2
    /// `system`/`user` payload through the seat proxy and capture server-reported usage; otherwise falls back to `self.judge`.
    fn ask_alignment(
        &self,
        kept: bool,
        routes: &[String],
        system: &str,
        user: &str,
        alignment_judge: Option<&AlignmentJudgeFn>,
    ) -> Result<(String, Option<StepInUsage>), String> {
        let mut misses = Vec::new();
        let mut combined: Option<String> = None;
        for route in routes.iter().filter(|r| !kept || self.local.shown_local(r)) {
            let reply = match fleetd_infra::scoped_words::engine(route) {
                Some((model, url)) => ask_step_in_engine(model, url, system, user).map(|(text, usage)| (text, Some(usage))),
                None => match alignment_judge {
                    Some(ask_v2) => ask_v2(route, system, user, STEP_IN_MAX_TOKENS),
                    None => {
                        let prompt = combined.get_or_insert_with(|| format!("{system}\n\n{user}"));
                        (self.judge)(route, prompt).map(|text| (text, None))
                    }
                },
            };
            match reply {
                Ok(answer) => return Ok(answer),
                Err(why) if why.contains(fleetd_infra::ownerwords::NO_TEXT) => return Ok((String::new(), None)),
                Err(why) => misses.push(format!("{route}: {why}")),
            }
        }
        Err(format!("no route answered: {}", misses.join("; ")))
    }

    /// Run the v2 step-in judge once on `new`. Returns `(None, None)` when `repeat.alignment_model` is unset, when no
    /// allowed route exists (e.g. a `kept` seat with no local alignment route), or when the judge errors; returns any
    /// server-reported [`StepInUsage`] even when the answer cannot be parsed so wasted tokens stay visible in the ledger.
    fn read_alignment(
        &self,
        kept: bool,
        routes: &[String],
        (new, tail): (&Message, Option<&str>),
        earlier: &[&Message],
        system: &str,
        alignment_judge: Option<&AlignmentJudgeFn>,
    ) -> (Option<Alignment>, Option<StepInUsage>) {
        if routes.is_empty() || (kept && routes.iter().all(|r| !self.local.shown_local(r))) {
            return (None, None);
        }
        let user = build_step_in_user_prompt(new, tail, earlier);
        match self.ask_alignment(kept, routes, system, &user, alignment_judge) {
            Ok((answer, usage)) => (parse_alignment(&answer, earlier), usage),
            Err(_) => (None, None),
        }
    }

    /// One question over a list, asked once more when the answer cannot be read. None: nothing on the list, or still no
    /// readable answer, which must not hold up the messages behind this one.
    fn pick<'l>(&self, kept: bool, prompt: &str, field: &str, listed: &[&'l str]) -> Result<Option<&'l str>, String> {
        let mut answer = self.ask(kept, prompt)?;
        if answer_json(&answer, field).is_none() { answer = self.ask(kept, prompt)?; }
        Ok(parse_pick(&answer, field, listed.iter().copied()))
    }

    /// The first question, and after a yes the same question again. Each yes is put in `held`, and one held there from an
    /// earlier pass is not asked for again.
    fn read(&self, kept: bool, new: &Message, tail: Option<&str>, earlier: &[&Message], held: &mut Vec<(String, String)>) -> Result<Read, String> {
        let prompt = build_prompt_with_tail(new, tail, earlier);
        held.retain(|(id, _)| *id == new.id);
        let mut answer = |n: usize| -> Result<Option<Option<Said>>, String> {
            if let Some((_, yes)) = held.get(n) { return Ok(parse_answer(yes, new, earlier)); }
            let text = self.ask(kept, &prompt)?;
            let read = parse_answer(&text, new, earlier);
            if matches!(read, Some(Some(_))) { held.push((new.id.clone(), text)); }
            Ok(read)
        };
        let said = match answer(0)? {
            None => return Ok(Read::Unusable),
            Some(None) => return Ok(Read::No),
            Some(Some(said)) => said,
        };
        Ok(match answer(1)? {
            None => Read::Unusable,
            Some(None) => Read::Unsure(said),
            // Either reading may name the earlier message, unless the two explicitly disagree on which one.
            Some(Some(again)) => {
                let earlier = match (&said.earlier, &again.earlier) {
                    (Some(a), Some(b)) if a.0 != b.0 => None,
                    (Some(a), _) => Some(a.clone()),
                    (None, b) => b.clone(),
                };
                Read::Yes(Said { earlier, ..said })
            }
        })
    }

    /// Count `said` on the open row it belongs to, or open one that names what should have caught it.
    fn count(&self, said: &mut Said, shelf: &Shelf<'_>, n: usize) -> Result<Option<Landed>, String> {
        if let Some((id, _, _)) = &said.earlier {
            let earlier = shelf.all.iter().find(|m| m.id == *id);
            let reply_chars = self.settings.get(REPLY_CHARS).or_else(|| crate::facts::catalog_default(REPLY_CHARS))
                .and_then(Value::as_u64).unwrap_or(400) as usize;
            // A same-session pair: both messages name the transcript they stand in, and the transcript shows the seat
            // had not answered the first by the time the second arrived. A message with no transcript is not a same-session
            // pair: it was never one ask to begin with, and opens a row as it always has.
            let one_ask = match earlier {
                Some(m) if m.place.is_some() && shelf.all[n].place.is_some() => !answered(m, &shelf.all[n], reply_chars),
                _ => false,
            };
            if one_ask { return Ok(None); }
        }
        let matters = self.rows.matters()?;
        let held = |said: &Said| said.earlier.as_ref().is_some_and(|e| matters.iter().any(|m| !m.closed && m.ids.contains(&e.0)));
        if !held(said) {
            let query = format!("{} {}", said.subject, said.words);
            let mut list: Vec<(String, String)> = matters.iter().filter(|m| !m.closed).rev().take(MATTERS_MAX).map(|m| (m.key.clone(), m.subject.clone())).collect();
            let tasks = self.rows.tasks()?;
            list.extend(alike_named(&query, &tasks, TASKS_ALIKE).into_iter().cloned());
            let open = crate::facts::ownerwords::open_directive_ids(self.settings, self.record);
            let directives = shelf.directives_for(n, &open);
            list.extend(directives.iter().map(|m| (short(&m.id), m.words.clone())));
            if !list.is_empty() {
                let ids: Vec<&str> = list.iter().map(|(id, _)| id.as_str()).collect();
                let pick = self.pick(shelf.kept.contains(&n), &matter_prompt(said, &list), "same", &ids)?;
                match pick.and_then(|id| directives.iter().find(|m| short(&m.id) == id)) {
                    // A directive of his is the earlier message itself; the row that holds it, if any, takes the repeat.
                    Some(m) => said.earlier = Some((m.id.clone(), m.at.clone(), m.words.clone())),
                    None => said.same = pick.map(str::to_owned),
                }
            }
            let earlier_private = said.earlier.as_ref().is_some_and(|e| shelf.all.iter().any(|m| m.id == e.0 && m.private));
            if said.same.is_none() && !held(said) && !shelf.all[n].private && !earlier_private {
                said.mechanism = self.mechanism(said, &query)?;
            }
        }
        let per_day = self.settings.get(ROWS_KEY).or_else(|| crate::facts::catalog_default(ROWS_KEY)).and_then(Value::as_u64).unwrap_or(5);
        // Every seat reads the rows; a DM is his and one seat's. The count goes there, his words and what they were about do not.
        redact_private(said, shelf, n);
        Ok(Some(self.rows.say(said, per_day as usize)?))
    }

    /// "none found" with the search, when no running setting or rule was built for it; empty when the reader names one.
    fn mechanism(&self, said: &Said, query: &str) -> Result<String, String> {
        let known = mechanisms(self.rules);
        let list = alike_named(query, &known, MECHANISMS_ALIKE);
        if !list.is_empty() {
            let names: Vec<&str> = list.iter().map(|(name, _)| name.as_str()).collect();
            if self.pick(false, &mechanism_prompt(said, &list), "mechanism", &names)?.is_some() {
                // A name with no commit or date behind it is a guess (3 of 8 wrong on the replay): the row leaves it out.
                return Ok(String::new());
            }
        }
        Ok(format!("none found ({} settings and rules searched for \"{}\")", known.len(), clip(&said.subject, 80)))
    }

    /// One ledger line for one message: what was read, where it was counted, its alignment-number classification, and any
    /// server-reported direct engine usage.
    fn write_down(&self, new: &Message, outcome: &str, said: Option<&Said>, landed: Option<&Landed>, alignment: Option<&Alignment>, usage: Option<&StepInUsage>) {
        let line = json!({"v": 1, "ts": crate::settle::prompt::now_iso(), "id": new.id, "at": new.at, "outcome": outcome,
            "subject": said.map(|s| s.subject.as_str()), "earlier": said.and_then(|s| s.earlier.as_ref()).map(|e| e.0.as_str()),
            "row": landed.map(|l| l.row.as_str()), "times": landed.map(|l| l.times),
            "how": landed.map(|l| match l.how { How::Joined => "joined", How::Opened => "opened", How::DayRow => "day-row" }),
            "corrects_agent": alignment.map(|a| a.corrects_agent),
            "already_agreed": alignment.map(|a| a.already_agreed),
            "kind": alignment.and_then(|a| a.kind.as_deref()),
            "earlier_id": alignment.and_then(|a| a.earlier_id.as_deref()),
            "usage": usage.map(StepInUsage::as_json)});
        crate::aftlog::append_bounded(&ledger_path(self.global_dir), format!("{line}\n").as_bytes());
    }

    /// Which of `all` he typed into a seat only a local model may read, in any copy of the message.
    fn kept(&self, rows: &[(Option<String>, Option<String>, String)], all: &[Message]) -> BTreeSet<usize> {
        if !self.local.on() { return BTreeSet::new(); }
        let texts = self.local.kept_texts(rows);
        all.iter().enumerate().filter(|(_, m)| texts.contains(&m.words)).map(|(n, _)| n).collect()
    }

    /// Which of `all` belong to a seat or family named by `repeat.skip_seats` (recorded by time only; never read by any model).
    fn skipped(&self, rows: &[(Option<String>, Option<String>, String)], all: &[Message]) -> BTreeSet<usize> {
        let list = self.skip_seats();
        if list.is_empty() { return BTreeSet::new(); }
        let texts = self.local.matches_listed(&list, rows);
        all.iter().enumerate().filter(|(_, m)| texts.contains(&m.words)).map(|(n, _)| n).collect()
    }

    /// One pass over the new messages, oldest first. Returns where their repeats were counted.
    pub fn pass(&self) -> Result<Vec<Landed>, String> {
        self.pass_with_alignment(None)
    }

    /// One pass over the new messages, using `alignment_judge` for structured v2 step-in calls on `seat:`/`router:`
    /// routes when bound by the front's composition.
    pub fn pass_with_alignment(&self, alignment_judge: Option<&AlignmentJudgeFn>) -> Result<Vec<Landed>, String> {
        let name = self.record.to_string_lossy().into_owned();
        let loaded = load_record_rows(self.record)?;
        let whole = loaded.whole;
        let Some(mut state) = ReadState::load(self.global_dir)? else {
            ReadState { record: name, offset: whole, ..ReadState::default() }.save(self.global_dir)?;
            return Ok(Vec::new());
        };
        if state.offset > whole || state.record != name {
            // The record was rewritten or another one is named: its old offsets mean nothing.
            ReadState { record: name, offset: whole, unread_days: state.unread_days, ..ReadState::default() }.save(self.global_dir)?;
            return Ok(Vec::new());
        }
        let withdrawn = crate::facts::ownerwords::withdrawn_ids(self.record);
        let mut all = Vec::with_capacity(loaded.rows.len());
        let mut seat_rows = Vec::with_capacity(loaded.rows.len());
        let mut seen = BTreeSet::new();
        for r in loaded.rows.iter() {
            if withdrawn.contains(&r.id) {
                continue;
            }
            seat_rows.push((r.seat.clone(), r.session.clone(), r.words.clone()));
            if seen.insert(r.words.as_str()) {
                all.push(Message {
                    id: r.id.clone(),
                    at: r.at.clone(),
                    words: r.words.clone(),
                    end: r.end,
                    private: r.private,
                    place: r.place.clone(),
                });
            }
        }
        let kept = self.kept(&seat_rows, &all);
        let skipped = self.skipped(&seat_rows, &all);
        for n in &kept { all[*n].private = true; }
        let alignment_routes = self.alignment_routes();
        let hosted = self.routes().iter().chain(alignment_routes.iter()).any(|r| !self.local.shown_local(r));
        let unreadable = self.routes().iter().all(|r| !self.local.shown_local(r));
        let step_in_system = if alignment_routes.is_empty() {
            None
        } else {
            let skip_seats = self.skip_seats();
            let examples_path = resolve_examples_path(self.global_dir, self.settings);
            Some(build_step_in_system(examples_path.as_deref(), &skip_seats))
        };
        let from = all.partition_point(|m| m.end <= state.offset);
        let shelf = Shelf { kept, skipped, hosted, ..Shelf::new(&all) };
        let mut counted = Vec::new();
        for (n, new) in all.iter().enumerate().skip(from).take(PER_PASS) {
            if shelf.skipped.contains(&n) {
                self.write_down(new, "skipped", None, None, None, None);
                state.why.clear();
                state.held.clear();
                state.tries = 0;
                state.offset = new.end;
                state.save(self.global_dir)?;
                continue;
            }
            // The cursor stays on a message until it is answered and, for a repeat, counted: the next pass asks again.
            let kept = shelf.kept.contains(&n);
            let earlier = shelf.earlier_for(n);
            let tail = (!kept || !unreadable || step_in_system.is_some()).then(|| agent_tail(new)).flatten();
            // No route may read it, now or at the next pass: passed at once and counted unread, so nothing waits behind it.
            if kept && unreadable { state.tries = TRIES; }
            let read = if kept && unreadable { Ok(Read::Unusable) } else { self.read(kept, new, tail.as_deref(), &earlier, &mut state.held) };
            let run_alignment = || -> (Option<Alignment>, Option<StepInUsage>) {
                let Some(system) = step_in_system.as_deref() else {
                    return (None, None);
                };
                let step_in_earlier = shelf.step_in_earlier_for(n);
                self.read_alignment(kept, &alignment_routes, (new, tail.as_deref()), &step_in_earlier, system, alignment_judge)
            };
            let done = read.and_then(|read| Ok(match read {
                Read::Yes(mut said) => match self.count(&mut said, &shelf, n).map_err(|why| format!("a repeat of his was read and not recorded: {why}"))? {
                    None => {
                        let (alignment, usage) = run_alignment();
                        self.write_down(new, "one-ask", Some(&said), None, alignment.as_ref(), usage.as_ref());
                        true
                    }
                    Some(landed) => {
                        let (alignment, usage) = run_alignment();
                        self.write_down(new, "yes", Some(&said), Some(&landed), alignment.as_ref(), usage.as_ref());
                        counted.push(landed);
                        true
                    }
                },
                Read::Unsure(mut said) => {
                    redact_private(&mut said, &shelf, n);
                    let (alignment, usage) = run_alignment();
                    self.write_down(new, "unsure", Some(&said), None, alignment.as_ref(), usage.as_ref());
                    true
                }
                Read::No => {
                    let (alignment, usage) = run_alignment();
                    self.write_down(new, "no", None, None, alignment.as_ref(), usage.as_ref());
                    true
                }
                Read::Unusable => false,
            }));
            match done {
                Err(why) => {
                    state.why = why.clone();
                    state.retry_at = self.now + RETRY_S;
                    state.save(self.global_dir)?;
                    return Err(why);
                }
                Ok(false) if state.tries + 1 < TRIES => {
                    state.tries += 1;
                    state.why = "the model's answer could not be used".into();
                    state.save(self.global_dir)?;
                    return Ok(counted);
                }
                Ok(false) => {
                    self.write_down(new, "unread", None, None, None, None);
                    *state.unread_days.entry(new.at.chars().take(10).collect()).or_insert(0) += 1;
                }
                Ok(true) => {}
            }
            state.why.clear();
            state.held.clear();
            state.tries = 0;
            state.offset = new.end;
            state.save(self.global_dir)?;
        }
        if from + PER_PASS >= all.len() {
            state.offset = whole;
            state.save(self.global_dir)?;
        }
        Ok(counted)
    }
}

/// One line per message read: yes, no, unsure or unread, and the row a yes was counted on.
pub fn ledger_path(global_dir: &Path) -> std::path::PathBuf {
    global_dir.join(".state").join("second-time.jsonl")
}

/// Everything that runs and could have caught a repeat, as (name, what it does): the settings of both catalogs and the
/// loaded rules.
fn mechanisms(rules: &[String]) -> Vec<(String, String)> {
    let (fleet, fab) = fleetd_store::settings::catalog::Catalog::shipped_merged_arcs();
    let mut out: BTreeMap<String, String> = [fleet, fab].iter().flat_map(|c| c.all_key_names().into_iter().map(|k| {
        let doc = c.entry(&k).and_then(|e| e.get("doc")).map(|d| fleetd_store::settings::val::to_serde(d).as_str().unwrap_or("").to_owned());
        (k, doc.unwrap_or_default())
    }).collect::<Vec<_>>()).collect();
    out.extend(rules.iter().map(|r| (format!("rule:{r}"), r.replace('_', " "))));
    out.into_iter().collect()
}

#[cfg(test)]
mod rchar_tests {
    use super::*;
    use std::io::Write as _;

    struct NoopRows;
    impl Rows for NoopRows {
        fn matters(&self) -> Result<Vec<Matter>, String> { Ok(Vec::new()) }
        fn tasks(&self) -> Result<Vec<(String, String)>, String> { Ok(Vec::new()) }
        fn say(&self, _: &Said, _: usize) -> Result<Landed, String> { Err("unused".into()) }
    }

    /// danger: stuck: secondtime::Reader::pass re-reads the entire multi-megabyte owner-words.jsonl from byte 0 on every due Stop instead of only newly appended bytes
    #[test]
    fn pass_reads_only_appended_record_delta() {
        let dir = std::env::temp_dir().join(format!("secondtime-rchar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let record = dir.join(".state/owner-words.jsonl");
        let pad = "word ".repeat(80);
        let mut body = String::with_capacity(1_600_000);
        for i in 0..3200usize {
            let line = json!({
                "id": format!("msg-{i:05}"),
                "at": "2026-12-25T10:00:00Z",
                "seat": "fleet-demodc",
                "session": "sess-1",
                "text": format!("message number {i} {pad}")
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        std::fs::write(&record, &body).unwrap();
        let offset_before_tail = body.len() as u64;
        let first_new = json!({
            "id": "msg-new-1",
            "at": "2026-12-25T10:01:00Z",
            "seat": "fleet-demodc",
            "session": "sess-1",
            "text": "check cache warm"
        })
        .to_string();
        std::fs::OpenOptions::new().append(true).open(&record).unwrap()
            .write_all(format!("{first_new}\n").as_bytes()).unwrap();

        ReadState { record: record.to_string_lossy().into_owned(), offset: offset_before_tail, ..ReadState::default() }
            .save(&dir).unwrap();
        let mut settings = BTreeMap::new();
        settings.insert(ENABLED_KEY.into(), json!(true));
        settings.insert("inject.aftlog_model".into(), json!(["fake-route"]));
        let local = crate::localread::LocalRead::read(&settings, &dir);
        let judge = |_route: &str, prompt: &str| -> Result<String, String> {
            if prompt.contains("step_in") {
                Ok(json!({"step_in": false, "kind": "", "again": 0}).to_string())
            } else {
                Ok(json!({"before": false, "words": "", "subject": "", "earlier": ""}).to_string())
            }
        };
        let reader = Reader {
            global_dir: &dir, record: &record, now: 1_798_221_500.0, settings: &settings,
            rules: &[], judge: &judge, local: &local, rows: &NoopRows,
        };
        // Cold pass warms the cache.
        reader.pass().unwrap();
        // Append one small new message and measure incremental pass rchar.
        let second_new = json!({
            "id": "msg-new-2",
            "at": "2026-12-25T10:02:00Z",
            "seat": "fleet-demodc",
            "session": "sess-1",
            "text": "second incremental message"
        })
        .to_string();
        std::fs::OpenOptions::new().append(true).open(&record).unwrap()
            .write_all(format!("{second_new}\n").as_bytes()).unwrap();
        let mark = fleetd_infra::proc::thread_read_mark();
        reader.pass().unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("thread_read_delta");
        let after_state = ReadState::load(&dir).unwrap().unwrap();
        let expected_len = std::fs::metadata(&record).unwrap().len();
        assert_eq!(after_state.offset, expected_len, "incremental pass must advance offset to EOF");
        // Verify a withdrawal sidecar added after warming the cache still filters the withdrawn id.
        let wpath = dir.join(".state/owner-words.withdrawn.jsonl");
        std::fs::write(&wpath, format!("{}\n", json!({"id": "msg-00001", "act": "withdraw"}))).unwrap();
        let withdrawn = crate::facts::ownerwords::withdrawn_ids(&record);
        let loaded = load_record_rows(&record).unwrap();
        assert!(loaded.rows.iter().any(|r| r.id == "msg-00001") && withdrawn.contains("msg-00001"));
        // Verify truncation/rewrite invalidates the cache cleanly.
        let short_line = json!({"id": "msg-short", "at": "2026-12-25T10:03:00Z", "text": "fresh short"}).to_string();
        std::fs::write(&record, format!("{short_line}\n")).unwrap();
        let reloaded = load_record_rows(&record).unwrap();
        assert_eq!(reloaded.rows.len(), 1);
        assert_eq!(reloaded.rows[0].id, "msg-short");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            delta < 64 * 1024,
            "incremental secondtime::Reader::pass must read only appended bytes (< 64 KiB), read {delta} B"
        );
    }
}
