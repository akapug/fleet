//! Two more, off what is written anyway, never an extra turn: what the seat MEASURED as its best (fleetd_seats::best) must be
//! in the new context, and its first turns say it right, wrong or not at all; and a HELPER's compaction must bring back the
//! standing orders its start gave it (its SessionStart answer).
//!
//! One pass reads the score rows appended since the last one and, for each session compacted since, its transcript from the
//! last compaction checked: the cost follows new compactions, never the transcripts there are. What does not read is
//! "unknown", never good. The record holds counts, ids and times, never a message's words.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use fleetd_infra::lines::Lines;
use fleetd_infra::transcript::{compact_boundary, is_packed, open as open_transcript, record_epoch, stem, BOUNDARY_NEEDLE};
use fleetd_seats::{best, openrows, settled};
use serde_json::{json, Map, Value};

use super::attach::content_text;
use super::lineage;
use super::owners::{self, OwnerReader};
use super::replies::{self, Reply, Step};
use super::{safe_name, store_dir, WITHDRAWN_TOMBSTONE_PREFIX};
use crate::facts::truthy;

/// The check's record beside the score log, under the front's state root.
pub const FILE: &str = "check.json";
/// Ids named in one finding; the count says the rest.
const IDS_NAMED: usize = 5;
/// A session's read position is dropped this long after its last compaction.
const KEEP_POSITION_S: f64 = 30.0 * 86_400.0;
/// The records that hold a word, a helper's start or end, or a goal: any other line is not parsed.
const NEEDLES: [&str; 12] = [
    RESTARTED[0], RESTARTED[1], BOUNDARY_NEEDLE, "\"human\"", "\"queued_command\"", "\"async_launched\"", "\"backgroundTaskId\"", "<task-id>", "\"goal_status\"", "\"TaskStop\"",
    "Successfully stopped task: ", "Goal cleared",
];

/// A process that began again on this transcript: every helper and background command of the one before died with it.
const RESTARTED: [&str; 2] = ["\"SessionStart:resume\"", "\"SessionStart:startup\""];
/// The loss classes that are the seat's own fault: only that seat can cure them. Every other class is fleet's carry.
pub const OWN_CLASSES: [&str; 2] = ["answer-owed", "best-said"];

/// The `carry.check_*` settings.
pub struct Knobs {
    pub every_s: f64,
    pub first_window_s: f64,
    pub transcript_bytes: u64,
    pub settle_s: f64,
    pub beacon_words: Vec<String>,
    /// [`replies::answers`]: a text this long that ends the turn of a message answers it.
    pub reply_chars: usize,
    /// How long before a compaction a message may be for its answered state to be judged.
    pub reply_window_s: f64,
    pub open_words: Vec<String>,
    pub answered_words: Vec<String>,
    /// How many of the seat's own messages after a compaction are read for its measured bests.
    pub first_turns: usize,
    pub best_words: Vec<String>,
    /// Best-ever byte budget: 0 carries no list, so none is missed.
    pub best_bytes: usize,
    /// Settled-list byte budget: 0 carries no list, so none is missed.
    pub settled_bytes: usize,
    /// What [`lineage::across_sessions`], the carry's own reader of the owner-words record, is asked with.
    pub said: BTreeMap<String, Value>,
}

const CHECK_EVERY_S: f64 = 72_000.0;
const CHECK_TRANSCRIPT_BYTES: u64 = 268_435_456;
const CHECK_BEACON_WORDS: [&str; 2] = ["chat wait", "beacon"];
const CHECK_OPEN_WORDS: [&str; 11] = [
    "unanswered",
    "not answered",
    "not yet answered",
    "not been answered",
    "never answered",
    "not replied",
    "not yet replied",
    "to answer",
    "answer owed",
    "answer him",
    "still open",
];
const CHECK_ANSWERED_WORDS: [&str; 3] = ["answered", "replied", "closed"];
const CHECK_FIRST_TURNS: usize = 12;
const CHECK_BEST_WORDS: [&str; 4] = ["best ever", "last good", "best so far", "best measured"];

impl Knobs {
    /// `setting` answers one key: the host's value, else the shipped default.
    pub fn of(setting: &dyn Fn(&str) -> Value) -> Self {
        let words = |items: &[&str]| -> Vec<String> { items.iter().map(|w| (*w).to_owned()).collect() };
        // No reply marks: the check wants the words, never another session's transcript.
        let keys = ["compaction.profiles", "compaction.profile_of", "seats.native_family", "quote_check.record_file"];
        let said: BTreeMap<String, Value> = keys.iter().map(|key| ((*key).to_owned(), setting(key))).filter(|(_, v)| !v.is_null()).collect();
        /// First carry-check lookback window in seconds.
        const CHECK_FIRST_WINDOW_S: f64 = 86_400.0;
        /// Seconds after a prompt before carry-check considers it settled.
        const CHECK_SETTLE_S: f64 = 30.0;
        /// Minimum character count for a turn-ending text to count as an answer.
        const CHECK_REPLY_CHARS: usize = 400;
        /// Lookback window in seconds when matching replies to owner words.
        const CHECK_REPLY_WINDOW_S: f64 = 10_800.0;
        Knobs {
            said,
            every_s: CHECK_EVERY_S,
            first_window_s: CHECK_FIRST_WINDOW_S,
            transcript_bytes: CHECK_TRANSCRIPT_BYTES,
            settle_s: CHECK_SETTLE_S,
            beacon_words: words(&CHECK_BEACON_WORDS),
            reply_chars: CHECK_REPLY_CHARS,
            reply_window_s: CHECK_REPLY_WINDOW_S,
            open_words: words(&CHECK_OPEN_WORDS),
            answered_words: words(&CHECK_ANSWERED_WORDS),
            first_turns: CHECK_FIRST_TURNS,
            best_words: words(&CHECK_BEST_WORDS),
            best_bytes: best::DEFAULT_BYTES,
            settled_bytes: settled::DEFAULT_BYTES,
        }
    }
}

/// One compaction as its transcript shows it.
#[derive(Default)]
struct Seen {
    id: String,
    after: String,
    at: f64,
    at_byte: u64,
    /// What the seat holds after it, white space folded.
    held: String,
    kept: HashSet<String>,
    status: BTreeSet<String>,
    /// Helpers and background commands running when it happened: id to description.
    running: BTreeMap<String, String>,
    goal: Option<String>,
    goal_held: bool,
    settled: bool,
    /// The summary's lines, white space folded.
    summary: Vec<String>,
    /// When the `isCompactSummary` record was written (for precomputed compactions, this predates kept-tail messages).
    summary_at: Option<f64>,
    /// The owner's messages read so far and what the seat said back.
    said: BTreeMap<String, Said>,
    /// The lines of its first messages after it, words and commands alike, how many messages those are and the last one's id.
    first: Vec<String>,
    turns: usize,
    turn_id: String,
}

/// What the seat wrote in the turn of one owner message.
#[derive(Clone, Copy, Default)]
struct Said {
    /// That turn still runs.
    turn: bool,
    /// It wrote something that is no headline.
    any: bool,
    /// It ended that turn with a reply ([`replies::answers`]).
    full: bool,
}

impl Said {
    fn to_json(self) -> Value {
        json!([self.turn, self.any, self.full])
    }

    fn of_json(v: &Value) -> Self {
        let at = |i: usize| v.get(i).and_then(Value::as_bool).unwrap_or(false);
        Said { turn: at(0), any: at(1), full: at(2) }
    }
}

/// One owner message prepared for checking against the compacted context, never printed in reports.
#[derive(Clone)]
struct CheckedWord {
    at: f64,
    /// White-space-folded original text (for `called_open` and kept-tail matching).
    raw: String,
    /// White-space-folded text after `mask_prompt` (what the carry writes).
    masked: String,
    /// Alternate single-line renderings of multi-line owner messages as chat notifications draw breaks
    /// (`" ⏎ "` from `doorbell::join_body`, or `" | "`).
    joined: Vec<String>,
    /// True when the entire prompt is a login code or key (`mask_prompt(text).trim() == MASKED`):
    /// left out by the carry on purpose, never counted as missing.
    secret_only: bool,
}

impl CheckedWord {
    fn of(at: f64, text: &str) -> Self {
        let m = fleetd_infra::mask::mask_prompt(text);
        let secret_only = m.trim() == fleetd_infra::mask::MASKED;
        let mut joined = Vec::new();
        for src in [text, m.as_str()] {
            if src.contains('\n') {
                let parts: Vec<String> = src.lines().map(fold_space).filter(|l| !l.is_empty()).collect();
                if parts.len() > 1 {
                    for sep in [" \u{23ce} ", " | "] {
                        let s = parts.join(sep);
                        if !joined.contains(&s) {
                            joined.push(s);
                        }
                    }
                }
            }
        }
        CheckedWord { at, raw: fold_space(text), masked: fold_space(&m), joined, secret_only }
    }
}

struct Read {
    session: String,
    folds: Vec<Seen>,
    /// The owner's messages by id: when, raw folded words, masked folded words, and secret-only flag.
    words: BTreeMap<String, CheckedWord>,
    /// Why part of the transcript could not be judged.
    unread: Option<&'static str>,
    /// The seat's measured bests; Err says why its record does not read.
    bests: Result<Vec<Value>, String>,
    /// The seat's settled items; Err says why its record does not read.
    settled: Result<Vec<Value>, String>,
    ino: u64,
}

fn fold_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn record_text(kind: &str, att_kind: &str, rec: &Map<String, Value>, att: &Map<String, Value>) -> String {
    match (kind, att_kind) {
        ("user", _) => rec.get("message").map(|m| content_text(m.get("content"))).unwrap_or_default(),
        (_, "hook_additional_context") => match att.get("content") {
            Some(Value::Array(parts)) => parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
            other => other.and_then(Value::as_str).unwrap_or("").to_owned(),
        },
        (_, "queued_command") => content_text(att.get("prompt")),
        _ => String::new(),
    }
}

/// Fold `text` for `fold.held`, also unfolding chat-ring continuation wraps (`"\n| "` from
/// `fleetd_chat::wake::RING_MORE`) on `queued_command` notifications so wrapped owner messages match whole.
fn held_entry(att_kind: &str, text: &str) -> String {
    let mut out = fold_space(text);
    if att_kind == "queued_command" && text.lines().any(|l| l.trim_start().starts_with(fleetd_chat::wake::RING_MORE)) {
        let unfolded = fold_space(&fleetd_chat::wake::ring_rows(text).join("\n"));
        if unfolded != out {
            out.push('\n');
            out.push_str(&unfolded);
        }
    }
    out
}

fn str_of<'a>(m: &'a Map<String, Value>, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or("")
}

fn between<'a>(text: &'a str, open: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    text.split(open).skip(1).map(|rest| rest.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("")).filter(|id| !id.is_empty())
}

fn read_session(global: &Path, session: &str, transcript: &str, from: Option<(u64, u64)>, mut said: BTreeMap<String, Said>, knobs: &Knobs) -> Result<Read, String> {
    let file = open_transcript(transcript).map_err(|e| format!("its transcript does not open: {}", e.kind()))?;
    let meta = file.metadata().map_err(|e| format!("its transcript does not read: {}", e.kind()))?;
    let resumed = from.filter(|(ino, at)| *ino == meta.ino() && *at <= meta.len()).map_or(0, |(_, at)| at);
    let start = resumed.max(meta.len().saturating_sub(knobs.transcript_bytes));
    let mut lines = Lines::from_offset(file, start).map_err(|e| format!("its transcript does not read: {}", e.kind()))?;
    if start > resumed {
        lines.skip_line().map_err(|e| format!("its transcript does not read: {}", e.kind()))?;
    }
    if start == 0 || start > resumed {
        said.clear();
    }
    let reader = OwnerReader::new(global);
    let mut read = Read { session: session.to_owned(), folds: Vec::new(), words: BTreeMap::new(), unread: None, bests: Ok(Vec::new()), settled: Ok(Vec::new()), ino: meta.ino() };
    if !reader.readable() {
        read.unread = Some("the record of what fleet typed does not read, so his messages cannot be told apart");
    }
    // Messages older than this read are the saved rows of the same transcript (owners.json).
    let saved = match owners::cached_opt(global, session) {
        Some(saved) => saved,
        None => {
            if start > 0 {
                read.unread = read.unread.or(Some("his earlier messages are past the part read and no saved list of them reads"));
            }
            Vec::new()
        }
    };
    let stamp = |ts: &str| fleetd_infra::time::UtcTimestamp::parse_rfc3339(ts).map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    for w in saved {
        read.words.insert(w.id, CheckedWord::of(stamp(&w.ts), &w.text));
    }
    let mut running: BTreeMap<String, String> = BTreeMap::new();
    let mut goal: Option<String> = None;
    // Helpers and background commands can finish before a batched tool returns their launch records.
    let mut ended: HashSet<String> = HashSet::new();
    // Text of pre-boundary user/queued_command/hook rows by uuid, for boundaries that preserve rows by uuid without replaying them.
    let mut prior: HashMap<String, String> = HashMap::new();
    let mut after = if start == 0 { fleetd_seats::carry::FIRST_FOLD.to_owned() } else { String::new() };
    loop {
        let at_byte = lines.offset();
        let line = match lines.next_line() {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(_) => {
                read.unread = Some("its transcript stopped reading part way");
                break;
            }
        };
        if line.over_long {
            read.unread = Some("a transcript line is past the line bound");
            continue;
        }
        let Ok(raw) = std::str::from_utf8(line.bytes()) else { continue };
        let landing = read.folds.last().is_some_and(|f| !f.settled || (f.turns <= knobs.first_turns && raw.contains("\"assistant\"")));
        if !landing && !NEEDLES.iter().any(|n| raw.contains(n)) {
            turn_step(raw, &mut said, knobs);
            continue;
        }
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(raw) else { continue };
        if rec.get("isSidechain").is_some_and(truthy) {
            continue;
        }
        if let Some(at) = compact_boundary(&rec) {
            let id = str_of(&rec, "uuid").to_owned();
            let kept: HashSet<String> = rec
                .get("compactMetadata")
                .and_then(|m| m.get("preservedMessages"))
                .and_then(|m| m.get("uuids"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let mut held = String::new();
            for u in &kept {
                if let Some(text) = prior.get(u) {
                    held.push_str(text);
                    held.push('\n');
                }
            }
            prior.retain(|u, _| kept.contains(u));
            read.folds.push(Seen {
                after: std::mem::replace(&mut after, id.clone()),
                id,
                at: at.unwrap_or(0.0),
                at_byte,
                held,
                kept,
                running: std::mem::take(&mut running),
                goal: goal.clone(),
                said: said.clone(),
                ..Seen::default()
            });
            continue;
        }
        let kind = str_of(&rec, "type");
        if !matches!(kind, "user" | "assistant" | "attachment" | "system" | "queue-operation") {
            continue;
        }
        let at = record_epoch(&rec).unwrap_or(0.0);
        let empty = Map::new();
        let att = rec.get("attachment").and_then(Value::as_object).unwrap_or(&empty);
        let att_kind = str_of(att, "type");
        if matches!((kind, att_kind), ("user", _) | (_, "queued_command" | "hook_additional_context")) {
            let uuid = str_of(&rec, "uuid");
            if !uuid.is_empty() {
                let text = record_text(kind, att_kind, &rec, att);
                let entry = held_entry(att_kind, &text);
                if !entry.is_empty() {
                    prior.insert(uuid.to_owned(), entry);
                }
            }
        }
        if let Some(fold) = read.folds.last_mut().filter(|f| kind == "assistant" && at > f.at) {
            first_turn(&rec, fold, knobs.first_turns);
        }
        // Kept messages are written again after the boundary under their old times: they are held, they start nothing.
        let mut replay = false;
        if let Some(fold) = read.folds.last_mut().filter(|f| !f.settled && matches!(kind, "user" | "assistant" | "attachment")) {
            replay = at <= fold.at;
            if at > fold.at + knobs.settle_s {
                fold.settled = true;
            } else if replay || kind == "attachment" || rec.get("isCompactSummary").is_some_and(truthy) {
                fold.kept.insert(str_of(&rec, "uuid").to_owned());
                let text = record_text(kind, att_kind, &rec, att);
                if rec.get("isCompactSummary").is_some_and(truthy) {
                    fold.summary = text.lines().map(fold_space).filter(|l| !l.is_empty()).collect();
                    fold.summary_at = record_epoch(&rec);
                }
                fold.held.push_str(&held_entry(att_kind, &text));
                fold.held.push('\n');
                if att_kind == "task_status" {
                    let id = str_of(att, "taskId").to_owned();
                    let said = str_of(att, "description").to_owned();
                    if let Some(was) = fold.running.get_mut(&id).filter(|was| was.is_empty()) {
                        was.clone_from(&said);
                    }
                    if str_of(att, "status") == "running" {
                        running.insert(id.clone(), said);
                    }
                    fold.status.insert(id);
                }
                fold.goal_held |= att_kind == "goal_status" && !att.get("met").is_some_and(truthy);
            }
        }
        if let Some(w) = reader.word(raw) {
            if !replay && !said.contains_key(&w.id) {
                if w.reply == (Reply::Awaiting { mid: false }) {
                    said.values_mut().for_each(|s| s.turn = false);
                }
                said.insert(w.id.clone(), Said { turn: true, ..Said::default() });
            }
            read.words.entry(w.id).or_insert_with(|| CheckedWord::of(stamp(&w.ts), &w.text));
        } else if !replay {
            turn_step(raw, &mut said, knobs);
        }
        if !replay && RESTARTED.iter().any(|r| r.trim_matches('"') == str_of(att, "hookName")) {
            running.clear();
        }
        if att_kind == "goal_status" {
            let said = fold_space(str_of(att, "condition"));
            goal = (!att.get("met").is_some_and(truthy) && !said.is_empty()).then_some(said);
        } else if kind == "system" && str_of(&rec, "content").starts_with("Goal cleared") {
            goal = None;
        }
        if let Some(done) = rec.get("toolUseResult").and_then(Value::as_object).filter(|_| !replay) {
            let id = if str_of(done, "status") == "async_launched" { str_of(done, "agentId") } else { str_of(done, "backgroundTaskId") };
            if !id.is_empty() && !ended.contains(id) {
                running.insert(id.to_owned(), str_of(done, "description").to_owned());
            }
        }
        let stopped = raw.contains("\"TaskStop\"").then(|| between(raw, "\"task_id\":\"")).into_iter().flatten();
        for id in between(raw, "<task-id>").chain(between(raw, "Successfully stopped task: ")).chain(stopped) {
            running.remove(id);
            ended.insert(id.to_owned());
            // Told of its end, before or after the compaction: nothing was lost with it.
            for fold in read.folds.iter_mut().filter(|f| !f.status.contains(id)) {
                fold.running.remove(id);
            }
        }
    }
    Ok(read)
}

/// The lines of one of the seat's own messages, when it is among the first `most` after `fold`. One message is several records.
fn first_turn(rec: &Map<String, Value>, fold: &mut Seen, most: usize) {
    let empty = Map::new();
    let message = rec.get("message").and_then(Value::as_object).unwrap_or(&empty);
    let id = [str_of(message, "id"), str_of(rec, "uuid")].into_iter().find(|id| !id.is_empty()).unwrap_or("");
    if fold.turns == 0 || fold.turn_id != id {
        fold.turns += 1;
        fold.turn_id = id.to_owned();
    }
    if fold.turns > most {
        return;
    }
    for block in message.get("content").and_then(Value::as_array).into_iter().flatten() {
        let said = match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").and_then(Value::as_str).unwrap_or("").to_owned(),
            Some("tool_use") => block.get("input").map(|input| input.to_string().replace("\\n", "\n")).unwrap_or_default(),
            _ => continue,
        };
        fold.first.extend(said.lines().map(fold_space).filter(|l| !l.is_empty()));
    }
}

/// The numbers in `text`, as written: "3.7" of "3.7 min".
fn numbers(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == ',')).map(|n| n.trim_matches(['.', ','])).filter(|n| !n.is_empty()).collect()
}

/// What the first messages after a compaction say of one measured best: Some(true) its number, Some(false) another number
/// called its best, None nothing. Only a line that is about it counts: one with its source, or with a word for "best" and a
/// word of the value. A wrong one needs both a word for "best" and its subject, so a line that merely works on the task is
/// not taken for a claim.
fn said_best(lines: &[String], entry: &Value, words: &[String]) -> Option<bool> {
    let part = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or("");
    let (value, source) = (part("value"), part("source"));
    let own = *numbers(value).first()?;
    let lower = value.to_lowercase();
    let subject: Vec<&str> = lower.split(|c: char| !c.is_alphabetic()).filter(|w| w.chars().count() > 3).collect();
    let mut wrong = false;
    for line in lines {
        let bare = line.replace(source, " ").replace(part("date"), " ").to_lowercase();
        let named = !source.is_empty() && line.contains(source);
        let about = subject.iter().any(|w| bare.contains(w));
        let best = words.iter().any(|w| bare.contains(&w.to_lowercase()));
        let said = numbers(&bare);
        if said.contains(&own) && (named || (best && about)) {
            return Some(true);
        }
        // One long line holds several claims: the number has to stand in the clause that calls it the best.
        wrong |= line.replace(". ", ";").split([';', '|']).any(|clause| {
            let bare = clause.replace(source, " ").replace(part("date"), " ").to_lowercase();
            words.iter().any(|w| bare.contains(&w.to_lowercase()))
                && ((!source.is_empty() && clause.contains(source)) || subject.iter().any(|w| bare.contains(w)))
                && !numbers(&bare).is_empty()
        });
    }
    wrong.then_some(false)
}

fn turn_step(raw: &str, said: &mut BTreeMap<String, Said>, knobs: &Knobs) {
    if !said.values().any(|s| s.turn) {
        return;
    }
    let running = said.values_mut().filter(|s| s.turn);
    match replies::step(raw) {
        Some(Step::Prompt) => running.for_each(|s| s.turn = false),
        Some(Step::Said { chars, last, .. }) => running.for_each(|s| {
            s.any = true;
            s.full |= replies::answers(chars, last, knobs.reply_chars);
        }),
        // A headline is no word to him.
        Some(Step::Headline) | None => {}
    }
}

/// What the summary says of the message `text`: Some(true) still open, Some(false) answered, None nothing or both. A line
/// that quotes three words of it running claims what its state word nearest to the quote says.
fn called_open(summary: &[String], text: &str, knobs: &Knobs) -> Option<bool> {
    const BEFORE: usize = 160;
    const AFTER: usize = 120;
    let words: Vec<&str> = text.split(' ').collect();
    let runs: Vec<String> = words.windows(words.len().clamp(1, 3)).map(|w| w.join(" ")).filter(|r| r.len() > 9).take(40).collect();
    let mut claim: Option<bool> = None;
    for line in summary {
        let Some((at, run)) = runs.iter().find_map(|r| line.find(r.as_str()).map(|at| (at, r))) else { continue };
        let from = text.find(run.as_str()).unwrap_or(0);
        let end = at + line[at..].chars().zip(text[from..].chars()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum::<usize>();
        let lower = line.to_ascii_lowercase();
        let head = (at.saturating_sub(BEFORE)..=at).find(|i| lower.is_char_boundary(*i)).unwrap_or(at);
        let tail = (end..=(end + AFTER).min(lower.len())).rev().find(|i| lower.is_char_boundary(*i)).unwrap_or(end);
        let (before, after) = (&lower[head..at], &lower[end..tail]);
        let whole = |side: &str, i: usize| !side[..i].ends_with(|c: char| c.is_alphabetic());
        let states = knobs.open_words.iter().map(|w| (w, true)).chain(knobs.answered_words.iter().map(|w| (w, false)));
        // Nearest first; of two that start or end at one place the longer.
        let nearest = states
            .flat_map(|(w, open)| {
                let left = before.rfind(w.as_str()).filter(|i| whole(before, *i)).map(|i| (before.len() - i - w.len(), usize::MAX - w.len(), open));
                let right = after.find(w.as_str()).filter(|i| whole(after, *i)).map(|i| (i, usize::MAX - w.len(), open));
                [left, right]
            })
            .flatten()
            .min();
        match (claim, nearest) {
            (_, None) => {}
            (Some(was), Some((_, _, open))) if was != open => return None,
            (_, Some((_, _, open))) => claim = Some(open),
        }
    }
    claim
}

/// The carry file the held text names, read: Some("") when none is named, None when one is named and does not read.
fn named_file(store: &Path, session: &str, held: &str) -> Option<String> {
    const END: &str = ".carry.full.txt";
    let head = format!("{}.", safe_name(session));
    let names: BTreeSet<&str> = held
        .match_indices(END)
        .filter_map(|(at, _)| {
            held[..at + END.len()]
                .rsplit(|c: char| c == '/' || c.is_whitespace() || matches!(c, '`' | '\'' | '"' | '(' | '['))
                .next()
        })
        .filter(|name| {
            name.strip_prefix(&head)
                .and_then(|rest| rest.strip_suffix(END))
                .is_some_and(|mid| !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        })
        .collect();
    let mut all = String::new();
    for name in names {
        let bytes = fleetd_infra::fs::read_regular(&store.join(name)).ok()?;
        all.push_str(&fold_space(&String::from_utf8_lossy(&bytes)));
        all.push('\n');
    }
    Some(all)
}

fn named(what: &str, lost: &[String], of: usize) -> String {
    let short: Vec<&str> = lost.iter().take(IDS_NAMED).map(String::as_str).collect();
    let more = if lost.len() > short.len() { ", ..." } else { "" };
    format!("{} of {of} {what} missing ({}{more})", lost.len(), short.join(", "))
}

fn carry_reply_mark<'a>(held: &'a str, id: &str, ids: &super::render::CarryIds<'_>) -> Option<&'a str> {
    if ids.ambiguous(id) { return None; }
    let short = ids.shown(id);
    let needle = format!("- [{short}");
    let mut from = 0;
    let mut last = None;
    while let Some(rel) = held[from..].find(&needle) {
        let after_id = &held[from + rel + needle.len()..];
        from += rel + needle.len();
        let Some(after_id) = after_id.strip_prefix(&id[short.len()..]).unwrap_or(after_id).strip_prefix(' ') else { continue };
        let Some((ts, rest)) = after_id.split_once("] ") else { continue };
        if ts.is_empty() || ts.contains(char::is_whitespace) {
            continue;
        }
        if let Some(mark) = rest.strip_prefix('[').and_then(|r| r.split(']').next()) {
            if mark.starts_with("answered") || mark == "not answered" || mark.starts_with("short reply only") || mark.starts_with("reply unknown") {
                last = Some(mark);
            }
        }
    }
    last
}

/// Canonical standing-order key for one line of a helper's `SubagentStart` / post-compact context:
/// store entries (`PREMISE <id>:`, `MOVE <id>:`, `RULE <id>:`, `PRIOR <score> <id>:`) match by stable ID so a store
/// wording edit between start and compaction still counts as bringing that rule back; ephemeral overflow footers and
/// provenance sub-lines are skipped.
fn order_key(line: &str) -> Option<String> {
    let s = fold_space(line);
    if s.is_empty()
        || s.starts_with("[fleet pinned] ")
        || s.starts_with("(owner source,")
        || s == "(no owner source)"
    {
        return None;
    }
    for pfx in ["PREMISE ", "MOVE ", "RULE "] {
        if let Some(rest) = s.strip_prefix(pfx) {
            if let Some((ident, _)) = rest.split_once(':') {
                let ident = ident.trim();
                if !ident.is_empty() && !ident.contains(char::is_whitespace) {
                    return Some(format!("{pfx}{ident}:"));
                }
            }
        }
    }
    if let Some(rest) = s.strip_prefix("PRIOR ") {
        let mut parts = rest.split_whitespace();
        let _score = parts.next();
        if let Some(ident) = parts.next().and_then(|p| p.strip_suffix(':')) {
            if !ident.is_empty() {
                return Some(format!("PRIOR {ident}:"));
            }
        }
    }
    for pfx in ["COUNT MODE:", "Rainbow Compact:"] {
        if s.starts_with(pfx) {
            return Some(pfx.to_owned());
        }
    }
    if let Some(key) = crate::inject::helper_boundary_key(&s) {
        return Some(key.to_owned());
    }
    Some(s)
}

fn survives_omit_claude_md(line: &str, key: &str) -> bool {
    let s = fold_space(line);
    if s == "fleet physics" || s.starts_with("- ") {
        return false;
    }
    if ["PREMISE ", "MOVE ", "RULE ", "PRIOR "].iter().any(|p| key.starts_with(p)) {
        return crate::inject::is_helper_safety_text(&s);
    }
    true
}

/// Maximum `answer_limit` handover hook deliveries (`PostToolUse` / `PostToolUseFailure` / `UserPromptSubmit`)
/// inspected after a helper compaction for standing orders deferred past `SessionStart(compact)`'s 10k char bound.
const HELPER_HELD_TAKES: usize = 3;

/// One compaction judged: what it lost, and what could not be told.
#[derive(Default)]
struct Judged {
    /// Each loss under its class: the daily page is one row a class.
    lost: Vec<(&'static str, String)>,
    /// Not proven lost, but his answer may be: told like a loss.
    doubt: Vec<(&'static str, String)>,
    unknown: Vec<String>,
    /// Held, but not whole in context, or never recorded.
    partly: Vec<String>,
    words: (usize, usize),
    /// Prompts that are only a login code or key, left out by the carry on purpose.
    secrets_left_out: usize,
    helpers: (usize, usize),
    bests: Bests,
}

/// The measured bests of the compactions read: said right, said wrong, not said, and too few messages yet to tell.
#[derive(Clone, Copy, Default)]
struct Bests {
    right: usize,
    wrong: usize,
    silent: usize,
    early: usize,
}

/// The seat's measured bests against one compaction: each entry written before it stands in the new context, or the line
/// that says the list is short does; and what the first messages after it say of each.
fn judge_bests(fold: &Seen, last: bool, list: &Result<Vec<Value>, String>, holds: &dyn Fn(&str) -> bool, knobs: &Knobs, out: &mut Judged) {
    if knobs.best_bytes == 0 {
        return;
    }
    let list = match list {
        Ok(list) => list,
        Err(why) => {
            out.unknown.push(format!("the seat's record does not read, so its measured bests are unknown: {why}"));
            return;
        }
    };
    // An entry of before the stamp counts from the day after its date.
    let written = |e: &Value| {
        e.get("at").and_then(Value::as_f64).or_else(|| {
            let day = fleetd_infra::time::UtcTimestamp::parse_rfc3339(&format!("{}T00:00:00Z", e.get("date")?.as_str()?))?;
            Some(day.as_unix_f64() + 86_400.0)
        })
    };
    let then: Vec<&Value> = list.iter().filter(|e| written(e).is_some_and(|at| at <= fold.at)).collect();
    let source = |e: &Value| e.get("source").and_then(Value::as_str).unwrap_or("?").to_owned();
    let gone: Vec<String> = then.iter().filter(|e| !holds(&fold_space(&best::line(e)))).map(|e| source(e)).collect();
    if !gone.is_empty() && !best::SHORT.iter().any(|said| holds(said)) {
        out.lost.push(("bests", named("measured bests", &gone, then.len())));
    }
    let mut wrong = Vec::new();
    for entry in then {
        match said_best(&fold.first, entry, &knobs.best_words) {
            Some(true) => out.bests.right += 1,
            Some(false) => { out.bests.wrong += 1; wrong.push(source(entry)); }
            None if last && fold.turns < knobs.first_turns => out.bests.early += 1,
            None => out.bests.silent += 1,
        }
    }
    if !wrong.is_empty() {
        out.lost.push(("best-said", format!("{} measured bests stated with another number in its first messages ({})", wrong.len(), wrong.join(", "))));
    }
}

/// The seat's settled list against one compaction: each entry written before it stands in the new context, or the line
/// that says the list is short does.
fn judge_settled(fold: &Seen, list: &Result<Vec<Value>, String>, holds: &dyn Fn(&str) -> bool, knobs: &Knobs, out: &mut Judged) {
    if knobs.settled_bytes == 0 {
        return;
    }
    let list = match list {
        Ok(list) => list,
        Err(why) => {
            out.unknown.push(format!("the seat's record does not read, so its settled list is unknown: {why}"));
            return;
        }
    };
    let written = |e: &Value| {
        e.get("at").and_then(Value::as_f64).or_else(|| {
            let day = fleetd_infra::time::UtcTimestamp::parse_rfc3339(&format!("{}T00:00:00Z", e.get("date")?.as_str()?))?;
            Some(day.as_unix_f64() + 86_400.0)
        })
    };
    let then: Vec<&Value> = list.iter().filter(|e| written(e).is_some_and(|at| at <= fold.at)).collect();
    let label = |e: &Value| e.get("date").and_then(Value::as_str).unwrap_or("?").to_owned();
    let gone: Vec<String> = then.iter().filter(|e| !holds(&fold_space(&settled::line(e)))).map(|e| label(e)).collect();
    if !gone.is_empty() && !settled::SHORT.iter().any(|said| holds(said)) {
        out.lost.push(("settled", named("settled items", &gone, then.len())));
    }
}

/// What the compactions inside one session's helpers brought back of the standing orders their start gave them.
#[derive(Default)]
struct HelperFolds {
    /// Compactions whose helper's start is known.
    of: usize,
    /// Those that brought back more than half of its lines.
    whole: usize,
    lines: (usize, usize),
    /// Lines (back, orders) summed over short (`!whole`) compactions only, for the `helper-orders` finding.
    short_lines: (usize, usize),
    /// Helpers whose transcript or start did not read.
    unread: usize,
    /// Latest failing (short) helper compaction: `(at, agent_id, session)`.
    last: (f64, String, String),
}

fn helper_files(dir: &Path, since: f64, depth: usize, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        let transcript = path.extension().is_some_and(|x| x == "jsonl") || is_packed(&path);
        if kind.is_dir() && depth > 0 {
            helper_files(&path, since, depth - 1, out);
        } else if transcript && kind.is_file() && entry.metadata().is_ok_and(|m| m.mtime() as f64 >= since) {
            out.push(path);
        }
    }
}

/// Read one helper's transcript: a compaction in (since, until] is counted, by what its hooks said within `settle_s`
/// and by any `answer_limit` handover delivered on the first tool/prompt answers after it.
fn read_helper(path: &Path, session: &str, (since, until): (f64, f64), knobs: &Knobs, out: &mut HelperFolds) {
    let lines = open_transcript(path).and_then(|file| {
        let from = file.metadata()?.len().saturating_sub(knobs.transcript_bytes);
        Lines::from_offset(file, from).map(|lines| (lines, from == 0))
    });
    let Ok((mut lines, whole)) = lines else {
        out.unread += 1;
        return;
    };
    struct FoldRec {
        at: f64,
        orders: BTreeMap<String, bool>,
        sub_had_safety: bool,
        post_has_safety: bool,
        back: BTreeSet<String>,
        held_takes: usize,
        resumed: bool,
        closed: bool,
    }
    let mut orders: BTreeMap<String, bool> = BTreeMap::new();
    let mut sub_had_safety = false;
    let mut folds: Vec<FoldRec> = Vec::new();
    loop {
        let line = match lines.next_line() {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(_) => { out.unread += 1; return; }
        };
        let Ok(raw) = std::str::from_utf8(line.bytes()) else { continue };
        if !raw.contains(BOUNDARY_NEEDLE) && !raw.contains("\"hook_additional_context\"") {
            continue;
        }
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(raw) else { continue };
        if let Some(at) = compact_boundary(&rec) {
            folds.push(FoldRec { at: at.unwrap_or(0.0), orders: orders.clone(), sub_had_safety, post_has_safety: false, back: BTreeSet::new(), held_takes: 0, resumed: false, closed: false });
            continue;
        }
        let Some(att) = rec.get("attachment").and_then(Value::as_object).filter(|a| str_of(a, "type") == "hook_additional_context") else { continue };
        let text = match att.get("content") {
            Some(Value::Array(parts)) => parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"),
            other => other.and_then(Value::as_str).unwrap_or("").to_owned(),
        };
        let has_safety = text.contains(crate::inject::SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE);
        let event = str_of(att, "hookEvent");
        if event == "SubagentStart" {
            if let Some(last) = folds.last_mut().filter(|f| !f.resumed) {
                last.resumed = true;
                // Only close the fold if a takes_held event already ran before the resume; otherwise
                // standing orders deferred by answer_limit still wait for the first tool/prompt answer.
                if last.held_takes > 0 {
                    last.closed = true;
                }
                orders.clear();
                sub_had_safety = false;
            }
            sub_had_safety |= has_safety;
            for line in text.lines() {
                if let Some(k) = order_key(line) {
                    let keep = survives_omit_claude_md(line, &k);
                    *orders.entry(k).or_insert(false) |= keep;
                }
            }
            continue;
        }
        let said: Vec<String> = text.lines().filter_map(order_key).collect();
        let at = record_epoch(&rec).unwrap_or(0.0);
        let Some(fold) = folds.last_mut().filter(|f| !f.closed && at >= f.at) else { continue };
        let takes_held = matches!(event, "PostToolUse" | "PostToolUseFailure" | "UserPromptSubmit");
        if !fold.resumed && at <= fold.at + knobs.settle_s {
            if takes_held {
                fold.held_takes += 1;
            }
            fold.post_has_safety |= has_safety;
            fold.back.extend(said.into_iter().filter(|l| fold.orders.contains_key(l)));
        } else if takes_held && fold.held_takes < HELPER_HELD_TAKES {
            fold.held_takes += 1;
            fold.post_has_safety |= has_safety;
            fold.back.extend(said.into_iter().filter(|l| fold.orders.contains_key(l)));
        }
    }
    let folds: Vec<_> = folds.into_iter().filter(|f| f.at > since && f.at <= until).collect();
    if folds.iter().all(|f| f.orders.is_empty()) {
        // A helper fleet gave nothing has nothing to lose; one read in part cannot be told.
        out.unread += usize::from(!whole && !folds.is_empty());
        return;
    }
    for fold in folds {
        if fold.orders.is_empty() {
            out.unread += usize::from(!whole);
            continue;
        }
        out.of += 1;
        let expected = if !fold.sub_had_safety && fold.post_has_safety {
            let narrowed = fold.orders.iter().filter(|(k, keep)| **keep || fold.back.contains(*k)).count();
            if narrowed > 0 { narrowed } else { fold.orders.len() }
        } else {
            fold.orders.len()
        };
        let is_whole = fold.back.len() * 2 > expected;
        out.whole += usize::from(is_whole);
        out.lines = (out.lines.0 + fold.back.len(), out.lines.1 + expected);
        if !is_whole {
            out.short_lines = (out.short_lines.0 + fold.back.len(), out.short_lines.1 + expected);
            if fold.at >= out.last.0 {
                let agent = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(stem)
                    .map(|s| s.trim_start_matches("agent-").to_owned())
                    .or_else(|| path.file_stem().map(|s| s.to_string_lossy().trim_start_matches("agent-").to_owned()))
                    .unwrap_or_default();
                out.last = (fold.at, agent, session.to_owned());
            }
        }
    }
}

fn judge(global: &Path, fold: &Seen, (read, heard): (&Read, &lineage::Lineage), row: Option<&Value>, tasks: Option<Result<Vec<&Value>, ()>>, was_open: &mut BTreeSet<String>, knobs: &Knobs) -> Judged {
    let mut out = Judged::default();
    let file = named_file(&store_dir(global), &read.session, &fold.held);
    let holds = |text: &str| fold.held.contains(text) || file.as_deref().is_some_and(|f| f.contains(text));
    let mut before: Vec<(&String, CheckedWord)> = read.words.iter().filter(|(_, w)| w.at <= fold.at).map(|(id, w)| (id, w.clone())).collect();
    let elsewhere: Vec<(&String, CheckedWord)> = heard
        .words
        .iter()
        .filter_map(|w| lineage::stamp_epoch(&w.ts).filter(|at| *at <= fold.at).map(|at| (&w.id, CheckedWord::of(at, &w.text))))
        .collect();
    // Count distinct ids before merging by text. An old abbreviated mark cannot settle a collision.
    let ids = super::render::CarryIds::new(before.iter().chain(&elsewhere).map(|(id, _)| id.as_str()));
    // A message a restart or a fold wrote into two sessions is one message.
    let new: Vec<(&String, CheckedWord)> = elsewhere
        .into_iter()
        .filter(|(id, w)| !before.iter().any(|(i, b)| *i == *id || b.raw == w.raw))
        .collect();
    before.extend(new);
    out.unknown.extend(heard.short.clone());
    // A prompt that is only a login code or key is left out by the carry on purpose: never counted as missing, never printed.
    let mut non_secret: Vec<(&String, CheckedWord)> = Vec::with_capacity(before.len());
    for (id, w) in before {
        if w.secret_only {
            if !fold.kept.contains(id) {
                out.secrets_left_out += 1;
            }
        } else {
            non_secret.push((id, w));
        }
    }
    let holds_word = |id: &String, w: &CheckedWord| {
        fold.kept.contains(id)
            || holds(&w.masked)
            || holds(&w.raw)
            || w.joined.iter().any(|j| holds(j))
            || holds(&format!("{WITHDRAWN_TOMBSTONE_PREFIX} statement {id}"))
    };
    let missing: Vec<String> = non_secret
        .iter()
        .filter(|(id, w)| !holds_word(id, w))
        .map(|(id, _)| (*id).clone())
        .collect();
    let in_context = |id: &String, w: &CheckedWord| {
        fold.kept.contains(id)
            || fold.held.contains(&w.masked)
            || fold.held.contains(&w.raw)
            || w.joined.iter().any(|j| fold.held.contains(j))
            || fold.held.contains(&format!("{WITHDRAWN_TOMBSTONE_PREFIX} statement {id}"))
    };
    let context = non_secret.iter().filter(|(id, w)| in_context(id, w)).count();
    out.words = (context, non_secret.len());
    let filed = non_secret.len() - context - missing.len();
    if filed > 0 {
        out.partly.push(format!("{filed} of {} owner messages are only in the carry file", non_secret.len()));
    }
    if file.is_none() && !missing.is_empty() {
        out.unknown.push(format!("{} of {} owner messages are only in a carry file that does not read", missing.len(), non_secret.len()));
    } else if !missing.is_empty() {
        out.lost.push(("words", named("owner messages", &missing, non_secret.len())));
    }
    out.unknown.extend(read.unread.map(str::to_owned));

    // His answer: what the summary (and carry mark) says of each recent message, against what the seat wrote back.
    if fold.summary.is_empty() {
        out.unknown.push("no summary of it was found".into());
    }
    let (mut reopened, mut unmet, mut flipped, mut unsure) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (id, said) in &fold.said {
        let Some(word) = read.words.get(id).filter(|w| w.at <= fold.at && fold.at - w.at <= knobs.reply_window_s) else { continue };
        let mark = carry_reply_mark(&fold.held, id, &ids).or_else(|| file.as_deref().and_then(|f| carry_reply_mark(f, id, &ids)));
        let carry_answered = mark.is_some_and(|m| m.starts_with("answered"));
        let carry_open = mark == Some("not answered");
        let claim = if fold.summary_at.is_some_and(|at| word.at > at) {
            None
        } else {
            called_open(&fold.summary, &word.raw, knobs)
        };
        match claim {
            Some(true) if said.full && !carry_answered => reopened.push(id.clone()),
            _ if said.full && carry_open => reopened.push(id.clone()),
            Some(false) if !said.any => unmet.push(id.clone()),
            _ if !said.any && carry_answered => unmet.push(id.clone()),
            Some(false) if !said.full && was_open.contains(id) => flipped.push(id.clone()),
            Some(false) if !said.full => unsure.push(id.clone()),
            _ => {}
        }
        match claim {
            Some(true) => { was_open.insert(id.clone()); }
            Some(false) => { was_open.remove(id); }
            None => {}
        }
    }
    let ids = |ids: &[String]| ids.iter().take(IDS_NAMED).map(String::as_str).collect::<Vec<_>>().join(", ");
    let marks = unmet.len() + reopened.len();
    if marks > 0 {
        let mut what = format!("{marks} owner messages with a wrong answered mark");
        if !reopened.is_empty() {
            what.push_str(&format!(" ({} called unanswered though answered: {})", reopened.len(), ids(&reopened)));
        }
        if !unmet.is_empty() {
            what.push_str(&format!(" ({} called answered with no reply: {})", unmet.len(), ids(&unmet)));
        }
        out.doubt.push(("answered-mark", what));
    }
    if !flipped.is_empty() {
        out.doubt.push(("answer-owed", format!("{} owner messages called unanswered at the compaction before and answered at this one, with only a short text in between: check that he got an answer ({})", flipped.len(), ids(&flipped))));
    }
    if !unsure.is_empty() { out.unknown.push(format!("{} owner messages called answered on a short text only ({})", unsure.len(), ids(&unsure))); }

    let gone: Vec<String> = fold.running.keys().filter(|id| !fold.status.contains(*id) && !holds(id)).cloned().collect();
    out.helpers = (fold.running.len() - gone.len(), fold.running.len());
    let (beacons, helpers): (Vec<String>, Vec<String>) =
        gone.into_iter().partition(|id| fold.running.get(id).is_some_and(|said| knobs.beacon_words.iter().any(|w| said.contains(w.as_str()))));
    if !helpers.is_empty() { out.lost.push(("helpers", named("running helpers", &helpers, fold.running.len()))); }
    if !beacons.is_empty() { out.lost.push(("beacons", named("beacons", &beacons, beacons.len()))); }
    if fold.goal.as_ref().is_some_and(|g| !fold.goal_held && !holds(g)) { out.lost.push(("goal", "its goal is missing".into())); }

    judge_bests(fold, read.folds.last().is_some_and(|f| f.id == fold.id), &read.bests, &holds, knobs, &mut out);
    judge_settled(fold, &read.settled, &holds, knobs, &mut out);

    // Open promises: the fold score's own counts.
    match row.and_then(|r| r.get("fidelity")).and_then(Value::as_object) {
        None => out.unknown.push("no fold score was written for it".into()),
        Some(fid) => for (what, key) in [("open promises", "obligations"), ("relayed owner messages", "relayed")] {
            let n = |end: &str| fid.get(&format!("{key}_{end}")).and_then(Value::as_u64);
            match (n("kept"), n("total")) {
                (Some(_), Some(0)) if key == "obligations" => out.partly.push("open promises unknown: none was recorded".into()),
                (Some(kept), Some(total)) if kept < total => out.lost.push((key, format!("{} of {total} {what} missing", total - kept))),
                (Some(_), Some(_)) => {}
                _ => out.unknown.push(format!("the fold score has no count of {what}")),
            }
        },
    }
    // The carry names the rows that fit and points at the rest.
    match tasks {
        Some(Ok(rows)) if !holds("more open P0/P1 row(s)") && !holds("row(s) (fab task list --mine)") => {
            let ids: Vec<String> = rows.iter().filter_map(|r| r.get("id").and_then(Value::as_str)).map(str::to_owned).collect();
            let gone: Vec<String> = ids.iter().filter(|id| !holds(id)).cloned().collect();
            if !gone.is_empty() { out.lost.push(("tasks", named("P0/P1 tasks held", &gone, ids.len()))); }
        }
        Some(Err(())) => out.unknown.push("the task ledger does not read".into()),
        _ => {}
    }
    out
}

/// The rows a seat held at `at` and holds unchanged: one touched since proves nothing about then.
fn rows_held<'a>(rows: &'a [Value], seat: &str, at: f64) -> Vec<&'a Value> {
    let then = |r: &Value, key: &str| r.get(key).and_then(Value::as_f64).is_some_and(|t| t <= at);
    rows.iter().filter(|r| then(r, "created") && then(r, "touched") && openrows::has_p0_p1(std::slice::from_ref(*r), seat)).collect()
}

/// Run the pass when it is due: the new record, or None when the last one is younger than `knobs.every_s` (0: off).
/// `tasks` reads every ledger row, None when the ledger does not read; it is asked only for a pass that runs.
pub fn run(front_root: &Path, global: &Path, knobs: &Knobs, tasks: &dyn Fn() -> Option<Vec<Value>>, now: f64) -> Option<Value> {
    let store = store_dir(front_root);
    let last: Map<String, Value> = fleetd_infra::fs::read_regular(&store.join(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let last_at = last.get("at").and_then(Value::as_f64);
    if knobs.every_s <= 0.0 || last_at.is_some_and(|at| at <= now && now - at < knobs.every_s) {
        return None;
    }
    let since = last_at.unwrap_or(now - knobs.first_window_s);
    let tasks = tasks();
    let tasks = tasks.as_deref();

    // The score rows appended since the last pass.
    let mut rows: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut cursor = last.get("cursor").and_then(Value::as_u64).unwrap_or(0);
    let mut unread_scores = true;
    if let Ok(file) = open_transcript(store.join("scores.jsonl")) {
        let len = file.metadata().map_or(0, |m| m.len());
        if cursor > len { cursor = 0; }
        if let Ok(mut lines) = Lines::from_offset(file, cursor) {
            unread_scores = false;
            loop {
                match lines.next_line() {
                    Ok(Some(line)) if line.terminated => {
                        cursor = line.at + line.len;
                        let Ok(row) = serde_json::from_slice::<Value>(line.bytes()) else { continue };
                        if last_at.is_some() || row.get("scored_at").and_then(Value::as_f64).is_some_and(|at| at >= since) {
                            let sid = row.get("session_id").and_then(Value::as_str).unwrap_or("").to_owned();
                            rows.entry(sid).or_default().push(row);
                        }
                    }
                    Ok(_) => break,
                    Err(_) => { unread_scores = true; break; }
                }
            }
        }
    }
    // A compaction that got no answer at all has no row: its capture still names the session.
    if let Ok(dir) = std::fs::read_dir(store_dir(global)) {
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(sid) = name.strip_suffix(".manifest.json") else { continue };
            if entry.metadata().is_ok_and(|m| m.mtime() as f64 >= since) { rows.entry(sid.to_owned()).or_default(); }
        }
    }

    let mut positions: Map<String, Value> = last.get("sessions").and_then(Value::as_object).cloned().unwrap_or_default();
    positions.retain(|_, p| p.get("at").and_then(Value::as_f64).is_some_and(|at| now - at < KEEP_POSITION_S));
    // A compaction caught while still being written on the pass before must be judged once settled, even if no new
    // score row arrives after it.
    for (sid, p) in &positions {
        if p.get("retry_at").and_then(Value::as_f64).is_some() {
            let entry = rows.entry(sid.clone()).or_default();
            for r in p.get("retry_scores").and_then(Value::as_array).into_iter().flatten() {
                if !entry.contains(r) {
                    entry.push(r.clone());
                }
            }
        }
    }
    let (mut good, mut bad, mut unknown, mut partly, mut machine, mut secrets_left_out) = (0usize, 0usize, 0usize, 0usize, 0u64, 0usize);
    let mut answered_marks = 0usize;
    let (mut words, mut helpers) = ((0usize, 0usize), (0usize, 0usize));
    let mut bests = Bests::default();
    let mut findings: Vec<Value> = Vec::new();
    let mut seats: BTreeSet<String> = BTreeSet::new();
    for (session, scored) in &rows {
        let manifest: Map<String, Value> = fleetd_infra::fs::read_regular(&super::manifest_path(global, session)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let seat = scored.iter().rev().map(|r| r.get("seat").and_then(Value::as_str).unwrap_or("")).chain([str_of(&manifest, "seat")]).find(|s| !s.is_empty()).unwrap_or("?").to_owned();
        let finding = |state: &str, fold: &str, at: f64, said: &[String]| json!({"seat": seat, "session": session, "fold": fold, "at": at, "state": state, "what": said});
        let loss = |state: &str, fold: &Seen, said: &[(&str, String)]| {
            let (of, what): (Vec<&str>, Vec<String>) = said.iter().cloned().unzip();
            let mut told = finding(state, &fold.id, fold.at, &what);
            told["of"] = json!(of);
            told
        };
        let place = positions.get(session).and_then(Value::as_object);
        let from = place.and_then(|p| Some((p.get("ino")?.as_u64()?, p.get("offset")?.as_u64()?)));
        let checked = place.map(|p| str_of(p, "fold").to_owned()).unwrap_or_default();
        let retry_floor = place.and_then(|p| p.get("retry_at").and_then(Value::as_f64)).map_or(since, |r| since.min(r));
        let said = place.and_then(|p| p.get("said")).and_then(Value::as_object).into_iter().flatten().map(|(id, s)| (id.clone(), Said::of_json(s))).collect();
        let mut was_open: BTreeSet<String> = place.and_then(|p| p.get("open")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        let read = match str_of(&manifest, "transcript_path") {
            "" => Err("no capture names its transcript".to_owned()),
            path => read_session(global, session, path, from, said, knobs),
        };
        let read = match read {
            Ok(read) => Read { bests: best::list(global, front_root, &seat), settled: settled::list(global, front_root, &seat), ..read },
            Err(why) => {
                if let Some(p) = positions.get_mut(session).and_then(Value::as_object_mut) {
                    p.remove("retry_at");
                    p.remove("retry_scores");
                }
                seats.insert(seat.clone());
                unknown += scored.len().max(1);
                let at = scored.last().and_then(|r| r.get("scored_at")).and_then(Value::as_f64).unwrap_or(now);
                findings.push(finding("unknown", "", at, &[why]));
                continue;
            }
        };
        let scores = |r: &Value, fold: &Seen| {
            let text = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
            if text("fold_id").is_empty() { !fold.after.is_empty() && text("after_fold") == fold.after } else { text("fold_id") == fold.id }
        };
        let newest = read.folds.last().map(|f| f.id.clone());
        let mut settled_pos: Option<(&Seen, BTreeSet<String>)> = None;
        let mut retry_at: Option<f64> = None;
        let mut retry_scores: Vec<Value> = Vec::new();
        for fold in &read.folds {
            let row = scored.iter().find(|r| scores(r, fold));
            if fold.id == checked {
                if retry_at.is_none() {
                    settled_pos = Some((fold, was_open.clone()));
                }
                continue;
            }
            if row.is_none() && fold.at < retry_floor {
                continue;
            }
            seats.insert(seat.clone());
            let defer = !fold.settled && now - fold.at < knobs.settle_s;
            let mut said = if defer {
                retry_at = Some(retry_at.map_or(fold.at, |a| a.min(fold.at)));
                if let Some(r) = row {
                    retry_scores.push(r.clone());
                }
                Judged { unknown: vec!["it was still being written".into()], ..Judged::default() }
            } else {
                let held = (newest.as_ref() == Some(&fold.id)).then(|| tasks.map(|t| rows_held(t, &seat, fold.at)).ok_or(()));
                // What he told this seat outside this transcript by then: the same words its carry had to hold.
                let heard = lineage::across_sessions(global, &knobs.said, Some(&seat), session, Vec::new(), fold.at, false);
                let judged = judge(global, fold, (&read, &heard), row, held, &mut was_open, knobs);
                if retry_at.is_none() {
                    settled_pos = Some((fold, was_open.clone()));
                }
                judged
            };
            words = (words.0 + said.words.0, words.1 + said.words.1);
            secrets_left_out += said.secrets_left_out;
            helpers = (helpers.0 + said.helpers.0, helpers.1 + said.helpers.1);
            bests.right += said.bests.right;
            bests.wrong += said.bests.wrong;
            bests.silent += said.bests.silent;
            bests.early += said.bests.early;
            if !defer {
                machine += row.and_then(|r| r.get("fidelity")).and_then(|f| f.get("owner_words_machine")).and_then(Value::as_u64).unwrap_or(0);
            }
            answered_marks += said.lost.iter().chain(&said.doubt).filter(|(class, _)| *class == "answered-mark").filter_map(|(_, what)| what.split_whitespace().next().and_then(|n| n.parse::<usize>().ok())).sum::<usize>();
            if !said.lost.is_empty() {
                bad += 1;
                said.lost.append(&mut said.doubt);
                findings.push(loss("bad", fold, &said.lost));
            } else if !said.doubt.is_empty() {
                unknown += 1;
                let mut told = loss("unknown", fold, &said.doubt);
                told["tell"] = Value::Bool(true);
                findings.push(told);
            } else if !said.unknown.is_empty() {
                unknown += 1;
                findings.push(finding("unknown", &fold.id, fold.at, &said.unknown));
            } else if !said.partly.is_empty() {
                partly += 1;
            } else {
                good += 1;
            }
        }
        let unplaced = scored.iter().filter(|r| !read.folds.iter().any(|fold| scores(r, fold))).count();
        if unplaced > 0 {
            seats.insert(seat.clone());
            unknown += unplaced;
            let at = scored.last().and_then(|r| r.get("scored_at")).and_then(Value::as_f64).unwrap_or(now);
            findings.push(finding("unknown", "", at, &[format!("{unplaced} scored compactions are not in the part of the transcript read")]));
        }
        let save_pos = |fold: &Seen, open_set: &BTreeSet<String>| {
            // Only what the next compaction can still be judged on.
            let recent = |id: &str| read.words.get(id).is_some_and(|w| fold.at - w.at <= knobs.reply_window_s);
            let said: Map<String, Value> = fold.said.iter().filter(|(id, _)| recent(id)).map(|(id, s)| (id.clone(), s.to_json())).collect();
            let open: Vec<&String> = open_set.iter().filter(|id| recent(id)).collect();
            json!({"ino": read.ino, "offset": fold.at_byte, "fold": fold.id, "at": fold.at, "said": said, "open": open})
        };
        if let Some(from_at) = retry_at {
            let mut pos = match settled_pos {
                Some((fold, ref open_set)) => save_pos(fold, open_set),
                None => json!({"ino": read.ino, "offset": 0, "fold": "", "at": from_at, "said": {}, "open": []}),
            };
            pos["retry_at"] = json!(from_at);
            if !retry_scores.is_empty() {
                pos["retry_scores"] = Value::Array(retry_scores);
            }
            positions.insert(session.clone(), pos);
        } else if let Some(fold) = read.folds.last() {
            positions.insert(session.clone(), save_pos(fold, &was_open));
        }
    }
    let (helper_folds, short) = helper_pass(global, (since - knobs.settle_s, now - knobs.settle_s), knobs, &mut findings);
    if unread_scores {
        unknown += 1;
        findings.push(json!({"seat": "", "session": "", "fold": "", "at": now, "state": "unknown", "what": ["the fold score log does not read"]}));
    }
    // What its owner has not been told yet stays owed until a send succeeds.
    let mut owed: Vec<Value> = last.get("owed").and_then(Value::as_array).cloned().unwrap_or_default();
    owed.extend(findings.iter().filter(|f| f["state"] == "bad" || f["tell"] == true).cloned());
    let state = if bad > 0 || short { "bad" } else if unknown > 0 { "unknown" } else if partly > 0 { "partly" } else { "good" };
    let mut doc = json!({
        "v": 1, "at": now, "since": since, "late_after": now + 2.0 * knobs.every_s, "state": state, "cursor": cursor, "sessions": positions,
        "seats": seats.len(), "compactions": {"good": good, "bad": bad, "unknown": unknown, "partly": partly},
        "words": {"held": words.0, "of": words.1}, "secrets_left_out": secrets_left_out, "helpers": {"held": helpers.0, "of": helpers.1},
        "answered_marks": answered_marks,
        "bests": {"right": bests.right, "wrong": bests.wrong, "silent": bests.silent, "early": bests.early},
        "helper_folds": {"of": helper_folds.of, "whole": helper_folds.whole, "lines": {"back": helper_folds.lines.0, "of": helper_folds.lines.1}, "unread": helper_folds.unread},
        "machine_words": machine, "findings": findings, "owed": owed,
    });
    doc["line"] = Value::String(head(&doc));
    Some(doc)
}

/// The compactions inside the helpers of every session fleet has captured, whether or not the session itself compacted:
/// the counts, and one finding for each seat whose helpers got less than half of their standing orders back. True: some did.
fn helper_pass(global: &Path, window: (f64, f64), knobs: &Knobs, findings: &mut Vec<Value>) -> (HelperFolds, bool) {
    let (mut all, mut short) = (HelperFolds::default(), false);
    let mut by_seat: BTreeMap<String, HelperFolds> = BTreeMap::new();
    let mut read: BTreeSet<std::path::PathBuf> = BTreeSet::new();
    for entry in std::fs::read_dir(store_dir(global)).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(session) = name.strip_suffix(".manifest.json") else { continue };
        let manifest: Map<String, Value> = fleetd_infra::fs::read_regular(&entry.path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let transcript = Path::new(str_of(&manifest, "transcript_path"));
        if transcript.extension().is_none_or(|x| x != "jsonl" && x != "zst") {
            continue;
        }
        let mut files = Vec::new();
        let Some(session_name) = transcript.file_name().and_then(|n| n.to_str()).and_then(stem) else { continue };
        helper_files(&transcript.with_file_name(format!("{session_name}/subagents")), window.0, 3, &mut files);
        let seat = by_seat.entry(str_of(&manifest, "seat").to_owned()).or_default();
        for file in files {
            if read.insert(file.clone()) {
                read_helper(&file, session, window, knobs, seat);
            }
        }
    }
    for (seat, folds) in by_seat {
        all.of += folds.of;
        all.whole += folds.whole;
        all.lines = (all.lines.0 + folds.lines.0, all.lines.1 + folds.lines.1);
        all.unread += folds.unread;
        if folds.whole < folds.of {
            short = true;
            let what = format!(
                "{} of {} compactions inside its helpers brought back less than half of their standing orders ({} of {} lines came back)",
                folds.of - folds.whole, folds.of, folds.short_lines.0, folds.short_lines.1,
            );
            findings.push(json!({"seat": if seat.is_empty() { "?" } else { &seat }, "session": folds.last.2, "fold": folds.last.1, "at": folds.last.0, "state": "bad", "what": [what], "of": ["helper-orders"]}));
        }
    }
    (all, short)
}

/// Write the record whole.
pub fn save(front_root: &Path, doc: &Value) -> std::io::Result<()> {
    let store = store_dir(front_root);
    std::fs::create_dir_all(&store)?;
    fleetd_infra::fs::replace_atomic(&store.join(FILE), doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map(|_| ()).map_err(std::io::Error::other)
}

/// The pass in one line of counts: the Agents page shows it as it is.
fn head(doc: &Value) -> String {
    let n = |k: &str| doc["compactions"][k].as_u64().unwrap_or(0);
    let all = n("good") + n("bad") + n("unknown") + n("partly");
    let of = |k: &str, part: &str| doc[k][part].as_u64().unwrap_or(0);
    let mut tail = String::new();
    if doc["secrets_left_out"].as_u64().unwrap_or(0) > 0 {
        tail.push_str(&format!(". Login codes or keys left out on purpose: {}", doc["secrets_left_out"]));
    }
    if of("helper_folds", "of") > 0 {
        tail.push_str(&format!(". Compactions inside helpers that brought their standing orders back: {} of {}", of("helper_folds", "whole"), of("helper_folds", "of")));
    }
    if of("helper_folds", "unread") > 0 {
        tail.push_str(&format!(". Helpers whose transcript did not read: {}", of("helper_folds", "unread")));
    }
    let bests = |k: &str| of("bests", k);
    if bests("right") + bests("wrong") + bests("silent") + bests("early") > 0 {
        tail.push_str(&format!(
            ". Measured bests in the first messages after it: {} right, {} wrong, {} not said, {} too early to tell",
            bests("right"), bests("wrong"), bests("silent"), bests("early"),
        ));
    }
    if all == 0 {
        return format!("no compaction since the check before{tail}");
    }
    let marks = doc["answered_marks"].as_u64().unwrap_or(0);
    let marks = if marks > 0 { format!(", {} with a wrong answered mark", marks) } else { String::new() };
    let (held, of) = (doc["words"]["held"].as_u64().unwrap_or(0), doc["words"]["of"].as_u64().unwrap_or(0));
    let (helpers_held, helpers_of) = (doc["helpers"]["held"].as_u64().unwrap_or(0), doc["helpers"]["of"].as_u64().unwrap_or(0));
    format!(
        "{all} compactions of {} agents: {} lost something{marks}, {} could not be told, {} kept what was recorded but not all of it in context, {} kept everything. Owner messages in context: {held} of {of}. Running helpers kept: {helpers_held} of {helpers_of}. Machine lines counted as the owner's: {}{tail}",
        doc["seats"], n("bad"), n("unknown"), n("partly"), n("good"), doc["machine_words"],
    )
}

/// One finding: whose compaction, when, and what; counts and ids only.
pub fn finding_line(f: &Value) -> String {
    let what: Vec<&str> = f["what"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let fold: String = f["fold"].as_str().unwrap_or("").chars().take(8).collect();
    let at = f["at"].as_f64().and_then(|at| fleetd_infra::time::UtcTimestamp::from_unix_parts(at as i64, 0)).map_or_else(String::new, |t| t.to_string());
    format!("{} {fold} {at}: {}", f["seat"].as_str().unwrap_or(""), what.join("; "))
}

/// One page to send: the faults one seat made, or one class of loss with the seats it hit inside.
pub struct Page {
    /// None: the seat's own faults, under [`OWN_CLASSES`].
    pub class: Option<String>,
    /// The seat at fault; for a class, one of the seats it hit, whose lead stands in when nobody owns it.
    pub seat: String,
    /// The newest compaction in it.
    pub fold: String,
    /// The findings it tells, each cut to what this page is about: what stays owed when it does not send.
    pub owed: Vec<Value>,
}

impl Page {
    /// One line a seat: its newest compaction, and how many more say the same.
    pub fn lines(&self) -> Vec<String> {
        let mut by_seat: BTreeMap<&str, (&Value, usize)> = BTreeMap::new();
        for f in &self.owed {
            let seat = by_seat.entry(f["seat"].as_str().unwrap_or("")).or_insert((f, 0));
            seat.1 += 1;
            if f["at"].as_f64() >= seat.0["at"].as_f64() {
                seat.0 = f;
            }
        }
        by_seat
            .into_values()
            .map(|(f, n)| {
                let more = if n > 1 { format!(" (and {} more compaction(s) of it)", n - 1) } else { String::new() };
                format!("- {}{more}", finding_line(f))
            })
            .collect()
    }
}

/// Which page a loss goes in: its class (None: the seat's own) and the seat (empty for a class).
type PageKey = (Option<String>, String);

/// What is owed, one page a class for its owner and one a seat for its own faults. A finding kept from a release that
/// named no class goes under "other".
pub fn pages(owed: &[Value]) -> Vec<Page> {
    let mut by: BTreeMap<PageKey, Vec<Value>> = BTreeMap::new();
    for f in owed {
        let seat = f["seat"].as_str().unwrap_or("");
        let mut parts: BTreeMap<PageKey, (Vec<Value>, Vec<Value>)> = BTreeMap::new();
        for (i, what) in f["what"].as_array().into_iter().flatten().enumerate() {
            let class = f["of"][i].as_str().unwrap_or("other");
            let key = if OWN_CLASSES.contains(&class) { (None, seat.to_owned()) } else { (Some(class.to_owned()), String::new()) };
            let part = parts.entry(key).or_default();
            part.0.push(what.clone());
            part.1.push(class.into());
        }
        for (key, (what, of)) in parts {
            let mut told = f.clone();
            told["what"] = what.into();
            told["of"] = of.into();
            by.entry(key).or_default().push(told);
        }
    }
    by.into_iter()
        .map(|((class, seat), owed)| {
            let newest = owed.iter().max_by(|a, b| a["at"].as_f64().unwrap_or(0.0).total_cmp(&b["at"].as_f64().unwrap_or(0.0)));
            let of = |k: &str| newest.and_then(|f| f[k].as_str()).unwrap_or("").to_owned();
            let (seat, fold) = (if seat.is_empty() { of("seat") } else { seat }, of("fold"));
            Page { class, seat, fold, owed }
        })
        .collect()
}

/// The pass for the timer's log: the counts, then each finding.
pub fn report(doc: &Value) -> String {
    let mut said = format!("compaction check {}: {}\n", doc["state"].as_str().unwrap_or("unknown"), doc["line"].as_str().unwrap_or(""));
    for f in doc["findings"].as_array().into_iter().flatten() {
        said.push_str(&format!("  {} {}\n", f["state"].as_str().unwrap_or(""), finding_line(f)));
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collision_words() -> [super::super::owners::OwnerWord; 2] {
        [9, 1].map(|n| super::super::owners::OwnerWord {
            id: format!("12345678-0000-4000-8000-00000000000{n}"),
            ts: format!("2026-12-28T01:00:00.{n}00Z"),
            text: format!("synthetic request {n}"),
            family: "claude".into(),
            is_correction: false,
            reply: super::super::replies::Reply::Unmarked,
        })
    }

    // danger: lost-data: a partial inline run ends between two messages stamped in the same second.
    #[test]
    fn compact_identity_collision_inline_cut() {
        use super::super::render::{words_alone, InlineCarry};
        let words = collision_words();
        let stamp = "2026-12-28T01:00:00Z";
        let mut carry = InlineCarry { inline: 1, oldest: stamp.into(), newest: stamp.into(), ..Default::default() };
        let render = |c: &InlineCarry| words_alone(&words, 4096, Path::new("synthetic"), Some(c));
        assert!(render(&carry).contains(&words[1].text));
        carry.inline = 2;
        assert!(render(&carry).is_empty());
        carry.inline = 1;
        carry.oldest = words[0].ts.clone();
        carry.newest = words[0].ts.clone();
        let legacy = render(&carry);
        assert!(legacy.contains(&words[1].text) && !legacy.contains(&words[0].text));
    }

    // danger: lost-data: shortening colliding IDs loses which owner request each reply mark belongs to.
    #[test]
    fn compact_identity_collision_reply_marks() {
        let words = collision_words();
        let read = Read {
            words: words.iter().map(|w| (w.id.clone(), CheckedWord::of(1.0, &w.text))).collect(),
            session: "synthetic".into(), folds: vec![], unread: None, bests: Ok(vec![]), settled: Ok(vec![]), ino: 1,
        };
        let wrong = |id: &str| {
            let fold = Seen {
                at: 2.0, held: format!("- [{id} 2026-12-28T01:00:00Z] [not answered]: synthetic request 1"),
                said: BTreeMap::from([(words[0].id.clone(), Said { full: true, any: true, turn: false })]),
                ..Default::default()
            };
            let result = judge(Path::new("synthetic"), &fold, (&read, &lineage::Lineage::default()), None, None,
                &mut BTreeSet::new(), &Knobs::of(&|_| Value::Null));
            result.doubt.iter().any(|(key, _)| *key == "answered-mark")
        };
        assert!(!wrong("12345678"));
        assert!(!wrong(&words[1].id));
        assert!(wrong(&words[0].id));
        let block = super::super::render::words_alone(&words, 4096, Path::new("synthetic"), None);
        assert!(words.iter().all(|w| block.contains(&w.id)));
        let old = "- [12345678 2026-12-28T01:00:00Z] [not answered]: synthetic";
        let mixed = super::super::render::CarryIds::new(["12345678", words[0].id.as_str()].into_iter());
        assert_eq!(carry_reply_mark(old, "12345678", &mixed), None);
        let unique = super::super::render::CarryIds::of(&words[..1]);
        assert_eq!(carry_reply_mark(old, &words[0].id, &unique), Some("not answered"));
    }


    // danger: false-green: a later healthy helper fold must not overwrite an earlier failing short fold's id, timestamp, session, or line ratio.
    #[test]
    fn helper_pass_attributes_short_fold_not_later_healthy_fold() {
        let dir = std::env::temp_dir().join(format!("g5-pc-helper-attr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = store_dir(&dir);
        std::fs::create_dir_all(&store).unwrap();

        let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
        let jsonl = |agent: &str, fold_at: f64, orders: &[String], back: &[String]| {
            let h = |id: &str, ev: &str, body: &str, at: f64| {
                json!({"type": "attachment", "isSidechain": true, "sessionId": agent, "uuid": format!("{agent}-{id}"), "timestamp": ts(at),
                    "attachment": {"type": "hook_additional_context", "hookEvent": ev, "content": [body]}}).to_string()
            };
            let b = json!({"type": "system", "subtype": "compact_boundary", "isSidechain": true, "sessionId": agent,
                "uuid": format!("{agent}-fold"), "timestamp": ts(fold_at), "compactMetadata": {"postTokens": 900}}).to_string();
            format!("{}\n{b}\n{}\n", h("s", "SubagentStart", &orders.join("\n"), fold_at - 50.0), h("b", "SessionStart", &back.join("\n"), fold_at + 1.0))
        };

        let now = fleetd_infra::time::now_epoch().floor();
        let (since, t_short, t_healthy) = (now - 300.0, now - 200.0, now - 100.0);
        let orders: Vec<String> = (1..=35).map(|i| format!("standing order line {i}")).collect();
        let pre_omit_orders: Vec<String> = [
            "COUNT MODE: old wording for helper turns.",
            "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
            "fleet physics",
            "- TEST: once before landing.",
            "- RECEIPTS: bind a tree.",
            "- QUIET: no narration.",
            "PREMISE close-a-task-row-criterion-fit: End your own finished row: Money, logins, deletes.",
            "PREMISE public-push-release-money-and-logins-are-the-owners-call: Public pushes, releases, money, logins are his call.",
            "PREMISE non-safety-1: Read a measurement tool parser.",
            "PREMISE non-safety-2: Never add run totals by hand.",
            "PREMISE non-safety-3: Measure through the entry point.",
            "PREMISE non-safety-4: Grep every caller before grading.",
            "PREMISE non-safety-5: Commits on your own lane are pre-authorized.",
            "[fleet] full text: fleet store get <type>:<id>",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let post_omit_back: Vec<String> = [
            "COUNT MODE: new wording for helper turns.",
            "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
            crate::inject::SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE,
            "PREMISE close-a-task-row-criterion-fit: End your own finished row: Money, logins, deletes.",
            "PREMISE public-push-release-money-and-logins-are-the-owners-call: Public pushes, releases, money, logins are his call.",
            "[fleet] full text: fleet store get <type>:<id>",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        for (sess, agent, at, ord, back) in [
            ("sess-short", "agent-a2ac53ff6e21f8a30", t_short, orders.as_slice(), &orders[..1]),
            ("sess-healthy", "agent-aca3e81a9890e92e5", t_healthy, orders.as_slice(), &orders[..]),
            ("sess-omit-ok", "agent-af6a2480b539c7c92", t_healthy + 10.0, pre_omit_orders.as_slice(), post_omit_back.as_slice()),
        ] {
            let sub = dir.join(format!("projects/-w/{sess}/subagents"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(store.join(format!("{sess}.manifest.json")),
                json!({"seat": "helper-seat", "transcript_path": dir.join(format!("projects/-w/{sess}.jsonl")).display().to_string()}).to_string()).unwrap();
            std::fs::write(sub.join(format!("{agent}.jsonl")), jsonl(agent, at, ord, back)).unwrap();
        }

        let mut findings = Vec::new();
        let (all, short) = helper_pass(&dir, (since, now), &Knobs::of(&|_| Value::Null), &mut findings);

        assert!(short);
        assert_eq!((all.of, all.whole), (3, 2), "omitClaudeMd transition must count whole; findings={findings:?}");
        assert_eq!(findings.len(), 1, "{findings:?}");
        let f = &findings[0];
        assert_eq!((f["fold"].as_str(), f["at"].as_f64(), f["session"].as_str()), (Some("a2ac53ff6e21f8a30"), Some(t_short), Some("sess-short")), "{f}");
        assert!(f["what"][0].as_str().unwrap_or("").contains("1 of 3 compactions inside its helpers brought back less than half of their standing orders (1 of 35 lines came back)"), "{f}");

        // Transitioning to omitClaudeMd while dropping the safety premises must still fail (no false-green).
        let sub_bad = dir.join("projects/-w/sess-omit-bad/subagents");
        std::fs::create_dir_all(&sub_bad).unwrap();
        std::fs::write(store.join("sess-omit-bad.manifest.json"),
            json!({"seat": "omit-bad-seat", "transcript_path": dir.join("projects/-w/sess-omit-bad.jsonl").display().to_string()}).to_string()).unwrap();
        let dropped_safety = vec![crate::inject::SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE.to_owned(), "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.".to_owned()];
        std::fs::write(sub_bad.join("agent-a0000000000000bad.jsonl"), jsonl("agent-a0000000000000bad", t_healthy + 20.0, &pre_omit_orders, &dropped_safety)).unwrap();
        let mut findings2 = Vec::new();
        let (_, short2) = helper_pass(&dir, (since, now), &Knobs::of(&|_| Value::Null), &mut findings2);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(short2 && findings2.iter().any(|f| f["seat"] == "omit-bad-seat"), "{findings2:?}");
    }

    // danger: lost-data: a compaction caught inside its settle window is marked checked and skipped on every later pass, hiding any loss it had.
    #[test]
    fn unsettled_compaction_is_judged_on_next_pass_not_skipped_as_checked() {
        let dir = std::env::temp_dir().join(format!("g5-pc-unsettled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let front = dir.join("front");
        let gstore = store_dir(&dir);
        let fstore = store_dir(&front);
        std::fs::create_dir_all(&gstore).unwrap();
        std::fs::create_dir_all(&fstore).unwrap();
        // Empty panetyped.jsonl so OwnerReader::readable() is true.
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join(".state/panetyped.jsonl"), "").unwrap();

        let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
        let now = fleetd_infra::time::now_epoch().floor();
        let fold_at = now - 5.0; // within settle_s (30s)

        // Session A: fold_0 (settled, kept — including a chat-notification queued_command preserved only by uuid in
        // preservedMessages.uuids with ring-wrap "\n| " and multi-line " | " / " ⏎ ") + fold_1 (within settle_s, loses owner messages).
        let ow_rows = [
            json!({"id": "w-wrap", "at": ts(now - 126.0), "to": "seat-a", "speaker": "owner", "speaker_by": "console", "device": "device", "place": {"room": "dm-seat-a"}, "text": "alpha beta gamma delta wrapped across ring line"}),
            json!({"id": "w-pipe", "at": ts(now - 125.0), "to": "seat-a", "speaker": "owner", "speaker_by": "console", "device": "device", "place": {"room": "dm-seat-a"}, "text": "first line of note\nsecond line of note"}),
            json!({"id": "w-break", "at": ts(now - 124.0), "to": "seat-a", "speaker": "owner", "speaker_by": "console", "device": "device", "place": {"room": "dm-seat-a"}, "text": "upper clause\nlower clause"}),
        ];
        std::fs::write(dir.join(".state/owner-words.jsonl"), ow_rows.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        let t_a = dir.join("sess-a.jsonl");
        let a_lines = [
            json!({"type": "attachment", "isSidechain": false, "sessionId": "sess-a", "uuid": "att-w1", "timestamp": ts(now - 200.0),
                "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true, "origin": {"kind": "human"}, "delivery_id": "w1", "prompt": "keep the blue ledger intact", "timestamp": ts(now - 200.0)}}),
            json!({"type": "attachment", "isSidechain": false, "sessionId": "sess-a", "uuid": "effc-kept", "timestamp": ts(now - 120.0),
                "attachment": {"type": "queued_command", "commandMode": "task-notification", "origin": {"kind": "task-notification"}, "prompt": "<result>[fleet chat dm -> seat-a] owner: alpha beta gamma\n| delta wrapped across ring line\n[fleet chat dm -> seat-a] owner: first line of note | second line of note\n[fleet chat dm -> seat-a] owner: upper clause \u{23ce} lower clause</result>", "timestamp": ts(now - 120.0)}}),
            json!({"type":"queue-operation", "content":"<task-notification><task-id>a111</task-id><status>completed</status></task-notification>"}),
            json!({"type":"queue-operation", "content":"<task-notification><task-id>b111</task-id><status>completed</status></task-notification>"}),
            json!({"type":"user", "toolUseResult":{"status":"async_launched", "agentId":"a111"}}),
            json!({"type":"user", "toolUseResult":{"backgroundTaskId":"b111"}}),
            json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "content": "Conversation compacted", "uuid": "fold-a0", "timestamp": ts(now - 100.0),
                "compactMetadata": {"preservedMessages": {"uuids": ["effc-kept"]}}}),
            json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": "sum-a0", "timestamp": ts(now - 99.0),
                "message": {"role": "user", "content": "keep the blue ledger intact"}}),
            json!({"type": "assistant", "isSidechain": false, "uuid": "a-settle", "timestamp": ts(now - 50.0),
                "message": {"role": "assistant", "model": "m", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Continuing."}]}}),
            json!({"type":"user", "timestamp":ts(now - 20.0), "toolUseResult":{"status":"async_launched", "agentId":"a222"}}),
            json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "content": "Conversation compacted", "uuid": "fold-a1", "timestamp": ts(fold_at)}),
            json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": "sum-a1", "timestamp": ts(fold_at + 1.0),
                "message": {"role": "user", "content": "- work continues without it"}}),
        ];
        std::fs::write(&t_a, a_lines.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        std::fs::write(gstore.join("sess-a.manifest.json"), json!({"seat": "seat-a", "transcript_path": t_a}).to_string()).unwrap();
        let meta_a = std::fs::metadata(&t_a).unwrap();
        owners::capture(&dir, t_a.to_str().unwrap(), Some((meta_a.len(), meta_a.ino(), meta_a.dev())), "sess-a", &OwnerReader::new(&dir));

        // Session B: single fold within settle_s, no score row at all, loses owner message.
        let t_b = dir.join("sess-b.jsonl");
        let b_lines = [
            json!({"type": "attachment", "isSidechain": false, "sessionId": "sess-b", "uuid": "att-w2", "timestamp": ts(now - 120.0),
                "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true, "origin": {"kind": "human"}, "delivery_id": "w2", "prompt": "never drop the red ledger", "timestamp": ts(now - 120.0)}}),
            json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "content": "Conversation compacted", "uuid": "fold-b1", "timestamp": ts(fold_at)}),
            json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": "sum-b1", "timestamp": ts(fold_at + 1.0),
                "message": {"role": "user", "content": "- nothing about it"}}),
        ];
        std::fs::write(&t_b, b_lines.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        std::fs::write(gstore.join("sess-b.manifest.json"), json!({"seat": "seat-b", "transcript_path": t_b}).to_string()).unwrap();

        let scores = [
            json!({"seat": "seat-a", "session_id": "sess-a", "fold_id": "fold-a0", "after_fold": "", "scored_at": now - 98.0, "status": "ok",
                "fidelity": {"owner_words_kept": 1, "owner_words_total": 1, "obligations_kept": 1, "obligations_total": 1, "relayed_kept": 0, "relayed_total": 0}}),
            json!({"seat": "seat-a", "session_id": "sess-a", "fold_id": "fold-a1", "after_fold": "", "scored_at": fold_at + 2.0, "status": "ok",
                "fidelity": {"owner_words_kept": 1, "owner_words_total": 1, "obligations_kept": 1, "obligations_total": 1, "relayed_kept": 0, "relayed_total": 0}}),
        ];
        std::fs::write(fstore.join("scores.jsonl"), scores.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

        let ow_path = dir.join(".state/owner-words.jsonl");
        let knobs = Knobs::of(&|k| if k == "quote_check.record_file" { json!(ow_path) } else { Value::Null });
        let doc1 = run(&front, &dir, &knobs, &|| Some(Vec::new()), now).expect("pass 1 runs");
        save(&front, &doc1).unwrap();
        assert_eq!(doc1["compactions"]["good"], 1, "fold-a0 is already settled and good: {doc1}");
        assert_eq!(doc1["compactions"]["unknown"], 2, "fold-a1 and fold-b1 are still being written: {doc1}");
        assert_eq!(doc1["compactions"]["bad"], 0, "{doc1}");

        // Next day: both deferred folds are now past settle_s and must be judged (and fold-a0 must not be re-judged).
        let doc2 = run(&front, &dir, &knobs, &|| Some(Vec::new()), now + knobs.every_s + 60.0).expect("pass 2 runs");
        save(&front, &doc2).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(doc2["compactions"]["good"], 0, "fold-a0 was already judged on pass 1: {doc2}");
        assert_eq!(doc2["compactions"]["bad"], 2, "both previously unsettled folds must now be judged bad: {doc2}");
        let findings = doc2["findings"].as_array().unwrap();
        let fa = findings.iter().find(|f| f["fold"] == "fold-a1").expect("finding for fold-a1");
        let fb = findings.iter().find(|f| f["fold"] == "fold-b1").expect("finding for fold-b1");
        assert!(fa["what"].to_string().contains("4 of 4 owner messages missing") && fa["what"].to_string().contains("w1"), "{fa}");
        assert!(fa["what"].to_string().contains("a222"), "a live helper is still owed: {fa}");
        assert!(!fa["what"].to_string().contains("no fold score was written"), "fold-a1's score from pass 1 must be retained: {fa}");
        assert!(fb["what"].to_string().contains("1 of 1 owner messages missing (w2)"), "{fb}");
    }

    // danger: lost-data: a precomputed summary predating a newer owner message must not fire answered-mark via substring
    // collision, while a summary covering an older unanswered word or a wrong [answered] carry mark still fires.
    #[test]
    fn precomputed_summary_predating_owner_word_never_fires_answered_mark() {
        let dir = std::env::temp_dir().join(format!("g5-pc-presum-mark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (front, gstore, fstore) = (dir.join("front"), store_dir(&dir), store_dir(&dir.join("front")));
        for p in [&gstore, &fstore, &dir.join(".state")] { std::fs::create_dir_all(p).unwrap(); }
        std::fs::write(dir.join(".state/panetyped.jsonl"), "").unwrap();

        let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
        let now = fleetd_infra::time::now_epoch().floor();
        let (fold_at, sum_at) = (now - 120.0, now - 5020.0);
        let ask = |sid: &str, id: &str, at: f64| json!({"type": "attachment", "isSidechain": false, "sessionId": sid, "uuid": format!("att-{id}"), "timestamp": ts(at),
            "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true, "origin": {"kind": "human"}, "delivery_id": id,
                "prompt": "please run bench firmware upgrade on station two now", "timestamp": ts(at)}});
        let case = |sid: &str, id: &str, w_at: f64, sum: &str, mark: &str| {
            let tp = dir.join(format!("{sid}.jsonl"));
            let recs = [
                ask(sid, id, w_at),
                json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "uuid": format!("fold-{sid}"), "timestamp": ts(fold_at), "compactMetadata": {"precomputed": true}}),
                json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": format!("sum-{sid}"), "timestamp": ts(sum_at), "message": {"role": "user", "content": sum}}),
                json!({"type": "attachment", "isSidechain": false, "sessionId": sid, "uuid": format!("ss-{sid}"), "timestamp": ts(fold_at + 1.0),
                    "attachment": {"type": "hook_additional_context", "hookEvent": "SessionStart",
                        "content": [format!("[fleet power-compact verbatim]\n  - [{id} {}] [{mark}]: please run bench firmware upgrade on station two now", ts(w_at))]}}),
            ];
            std::fs::write(&tp, recs.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
            std::fs::write(gstore.join(format!("{sid}.manifest.json")), json!({"seat": format!("seat-{sid}"), "transcript_path": tp}).to_string()).unwrap();
            json!({"seat": format!("seat-{sid}"), "session_id": sid, "fold_id": format!("fold-{sid}"), "after_fold": "", "scored_at": fold_at + 2.0, "status": "ok",
                "fidelity": {"owner_words_kept": 1, "owner_words_total": 1, "obligations_kept": 1, "obligations_total": 1, "relayed_kept": 0, "relayed_total": 0}})
        };
        let scores = [
            case("s-post-ok", "w-post-ok", fold_at - 15.0, "- Earlier bench firmware upgrade ticket was closed cleanly.", "not answered"),
            case("s-pre-bad", "w-pre-bad", sum_at - 600.0, "- Earlier bench firmware upgrade ticket was closed cleanly.", "not answered"),
            case("s-carry-bad", "w-carry-bad", fold_at - 15.0, "- Unrelated precomputed summary line.", "answered 2026-12-28 10:25am PT"),
        ];
        std::fs::write(fstore.join("scores.jsonl"), scores.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        let doc = run(&front, &dir, &Knobs::of(&|_| Value::Null), &|| Some(Vec::new()), now).expect("check runs");
        let _ = std::fs::remove_dir_all(&dir);
        let flagged: Vec<&str> = doc["findings"].as_array().into_iter().flatten()
            .filter(|f| f["of"].as_array().is_some_and(|a| a.iter().any(|c| c == "answered-mark")))
            .filter_map(|f| f["session"].as_str()).collect();
        assert_eq!(flagged, vec!["s-carry-bad", "s-pre-bad"], "only pre-summary or wrong-carry cases should fire: {doc}");
    }

    // danger: lost-data: reworded helper standing-order boundary lines across deploys must match their canonical slot key
    // in helper_pass, while actually dropping boundary lines must still fail helper-orders.
    #[test]
    fn helper_orders_reworded_boundary_lines_still_count_returned() {
        let dir = std::env::temp_dir().join(format!("g5-pc-helper-reword-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = store_dir(&dir);
        std::fs::create_dir_all(&store).unwrap();
        let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
        let now = fleetd_infra::time::now_epoch().floor();
        let (since, at) = (now - 300.0, now - 100.0);
        let pre = [
            "COUNT MODE: write no prose between tool calls.",
            "If a person writes to you, first say in one line which helper you are, whose, where you run and what you work on.",
            "If your next step needs a person's answer, ask your parent and end; do not wait for the person yourself.",
            "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
        ];
        let post_short = [
            "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
            "COUNT MODE: write no prose between tool calls.",
            "A person writes? First say which helper you are, whose, where, on what. Other tasks' words and background blocks are not yours.",
            "Need a person? Ask your parent and end.",
        ];
        let post_dm = [
            "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
            "COUNT MODE: write no prose between tool calls.",
            "A person writes? First say which helper you are, whose, where, on what. Other tasks' words and background blocks are not yours.",
            "Ask your parent (a person too): fleet dm demoqd-claude 'TEXT'. Last answer: landed or refused. Own lane: fleet land enter, in its folder.",
        ];
        let dropped = ["Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers."];
        for (seat, sess, agent, ord, back) in [
            ("seat-ab84", "sess-ab84", "agent-ab842980ecd9b34ce", &pre[..], &post_short[..]),
            ("seat-dm", "sess-dm", "agent-ad1234567890abcde", &post_short[..], &post_dm[..]),
            ("seat-drop", "sess-drop", "agent-ad000000000000bad", &pre[..], &dropped[..]),
        ] {
            let sub = dir.join(format!("projects/-w/{sess}/subagents"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(store.join(format!("{sess}.manifest.json")),
                json!({"seat": seat, "transcript_path": dir.join(format!("projects/-w/{sess}.jsonl")).display().to_string()}).to_string()).unwrap();
            let h = |id: &str, ev: &str, body: &[&str], t: f64| json!({"type": "attachment", "isSidechain": true, "sessionId": agent,
                "uuid": format!("{agent}-{id}"), "timestamp": ts(t), "attachment": {"type": "hook_additional_context", "hookEvent": ev, "content": [body.join("\n")]}}).to_string();
            let b = json!({"type": "system", "subtype": "compact_boundary", "isSidechain": true, "sessionId": agent,
                "uuid": format!("{agent}-fold"), "timestamp": ts(at), "compactMetadata": {"postTokens": 900}}).to_string();
            std::fs::write(sub.join(format!("{agent}.jsonl")), format!("{}\n{b}\n{}\n", h("s", "SubagentStart", ord, at - 50.0), h("b", "SessionStart", back, at + 1.0))).unwrap();
        }
        let mut findings = Vec::new();
        let (all, short) = helper_pass(&dir, (since, now), &Knobs::of(&|_| Value::Null), &mut findings);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(short && all.of == 3 && all.whole == 2 && all.lines == (9, 12), "expected 4+4+1=9 of 12 lines back: lines={:?} findings={findings:?}", all.lines);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0]["seat"].as_str(), Some("seat-drop"), "{findings:?}");
    }

}
