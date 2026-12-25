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
use std::path::Path;

use crate::powercompact::{answers, step, Step};
use fleetd_infra::fs::read_regular;
use fleetd_infra::lines::Lines;
use fleetd_infra::ownerwords::ReadState;
use fleetd_tasks::secondtime::{How, Landed, Matter, Said};
use serde_json::{json, Value};

pub const ENABLED_KEY: &str = "repeat.enabled";
pub const ALIGNMENT_MODEL_KEY: &str = "repeat.alignment_model";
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

pub const ALIGNMENT_KINDS: &[(&str, &str)] = &[
    ("history", "Did not look up what was built or decided"),
    ("slow_or_idle", "Too slow, or places idle beside a queue"),
    ("too_tight", "A check, limit or permission too tight"),
    ("one_case_or_low_aim", "Cured one case, or aimed too low"),
    ("wrong_agent", "Wrong agent or model, or the lead did the work itself"),
    ("unfinished_or_off", "Left unfinished or switched off"),
    ("unchecked_claim", "Stated something unchecked"),
    ("asked_him", "Asked him, or left him the work"),
    ("built_unused", "Built, but agents do not use it"),
    ("old_names_times", "Old names, times"),
    ("overread_words", "Read more into his words than he said"),
    ("wasteful_method", "Wasteful method"),
];

pub const ALIGNMENT_QUESTION: &str = "You read one new message that a person, the owner, typed to an AI agent, and some of his earlier messages.
Answer two closed questions and pick one kind:
1. \"does this correct what an agent said or did?\" (\"corrects_agent\"): true if he corrects, pushes back on, or points out \
something an agent got wrong, missed, forgot to look up, left unfinished/off, claimed without checking, made too slow/idle, \
restricted too tightly, routed to the wrong agent, left for him to do, or over-interpreted. false if it is his own new idea, \
new task, next step, status update, factual answer, praise, plain question, or change of his mind.
2. \"had an agent already agreed to this?\" (\"already_agreed\"): false whenever corrects_agent is false. When corrects_agent is true, \
answer true if ANY of these holds: (a) an earlier message in EARLIER MESSAGES raised the same rule, ask, or problem; \
(b) his new message states or implies this was already decided, agreed, built, or asked before (e.g. \"still\", \"again\", \
\"already\", \"we decided\", \"I thought we\", \"supposed to\", \"why didn't\"); or (c) it corrects a repeat breach of an \
established standing rule (look up prior work/decisions before acting; keep machines/seats busy beside a queue; keep checks/permissions \
loose unless proven harm; fix the class not one case; delegate to the right expert/worker; verify live state before claiming; \
finish and enable what was built; do not push agent work onto the owner). Answer false when he is correcting a new, one-off mistake \
or first-time issue rather than a previously agreed rule or prior ask.
3. \"kind\": when corrects_agent is false, answer \"none\". When corrects_agent is true, pick the single best key (follow the tie-breakers):
- history: Did not look up what was already built, decided, discussed, or exists in code/docs/history/sessions (choose history over unchecked_claim when the gap is forgetting or failing to search prior work or decisions)
- slow_or_idle: Too slow, stalled queue/landing, low throughput, or machines/cores/seats sitting idle beside work (choose slow_or_idle over unfinished_or_off when the complaint is speed, backlog, or idle capacity)
- too_tight: A check, guard, limit, cap, refusal, or permission is too tight or blocking valid work (choose too_tight over slow_or_idle when a specific rule/limit/gate is what blocks or throttles)
- one_case_or_low_aim: Cured only one case/symptom instead of the general class, aimed too low, or took a timid workaround
- wrong_agent: Wrong agent, seat, project, or model/family took the work, or the lead did worker implementation itself instead of delegating
- unfinished_or_off: Left a feature, fix, rollout, or service half-finished, unmerged, unwired, or switched off
- unchecked_claim: Stated a live fact, number, status, or guess without checking the live system/logs/files (use only for unverified current-state claims, not missed history)
- asked_him: Asked the owner a question or left manual work for him that an agent should have resolved or done itself
- built_unused: Built a tool, feature, rule, or page, but agents or the system do not actually use it
- old_names_times: Used outdated names/labels or wrong timestamps/time zones (e.g. UTC instead of Pacific time)
- overread_words: Read more into the owner's words than he actually said, or invented a constraint he did not state
- wasteful_method: Used a wasteful, noisy, or overly expensive method when a simpler one exists
4. \"earlier_id\": when already_agreed is true, the 8-character id in brackets from EARLIER MESSAGES where the same rule, ask, or \
problem came up earlier, or empty \"\" if none listed is the same matter.

Answer with one JSON line only:
{\"corrects_agent\": true or false, \"already_agreed\": true or false, \"kind\": \"<kind or none>\", \"earlier_id\": \"<8-char id or empty>\"}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alignment {
    pub corrects_agent: bool,
    pub already_agreed: bool,
    pub kind: String,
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
    while lines.offset() < until {
        let Ok(Some(line)) = lines.next_line() else { return false };
        let Ok(line) = std::str::from_utf8(line.bytes()) else { return false };
        match step(line) {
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
}

fn clip(words: &str, max: usize) -> String {
    let n = words.chars().count();
    if n <= max { return words.to_owned(); }
    let head: String = words.chars().take(max * 2 / 3).collect();
    let tail: String = words.chars().skip(n - max / 3).collect();
    format!("{head} [...] {tail}")
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn minute(at: &str) -> String {
    at.chars().take(16).collect()
}

/// The question about one message, whole.
pub fn build_prompt(new: &Message, earlier: &[&Message]) -> String {
    let mut out = format!("{QUESTION}\n\nEARLIER MESSAGES (oldest first):\n");
    for m in earlier {
        out.push_str(&format!("[{}] {} {}\n", short(&m.id), minute(&m.at), clip(&m.words, EARLIER_CHARS)));
    }
    out.push_str(&format!("\nTHE NEW MESSAGE ({}):\n{}\n\nAnswer with the one JSON line only.", minute(&new.at), clip(&new.words, NEW_CHARS)));
    out
}

pub fn build_alignment_prompt(new: &Message, earlier: &[&Message]) -> String {
    let mut out = format!("{ALIGNMENT_QUESTION}\n\nEARLIER MESSAGES (oldest first):\n");
    for m in earlier {
        out.push_str(&format!("[{}] {} {}\n", short(&m.id), minute(&m.at), clip(&m.words, EARLIER_CHARS)));
    }
    out.push_str(&format!("\nTHE NEW MESSAGE ({}):\n{}\n\nAnswer with the one JSON line only.", minute(&new.at), clip(&new.words, NEW_CHARS)));
    out
}

/// Parse the model's alignment-number answer about a message: `None` when unusable or carrying an unknown kind.
/// An `earlier_id` not present among `earlier` (or shorter than 8 characters) is dropped; `!corrects_agent` normalises
/// `already_agreed` to false, `kind` to `"none"`, and `earlier_id` to `None`.
pub fn parse_alignment(answer: &str, earlier: &[&Message]) -> Option<Alignment> {
    let doc = answer_json(answer, "corrects_agent")?;
    let corrects_agent = doc.get("corrects_agent")?.as_bool()?;
    let already_agreed = doc.get("already_agreed")?.as_bool()?;
    if !corrects_agent {
        return Some(Alignment { corrects_agent: false, already_agreed: false, kind: "none".into(), earlier_id: None });
    }
    let raw_kind = doc.get("kind").and_then(Value::as_str)?.trim().to_ascii_lowercase();
    let kind = ALIGNMENT_KINDS.iter().find(|(k, _)| *k == raw_kind).map(|(k, _)| (*k).to_owned())?;
    let earlier_id = if already_agreed {
        let raw_id = doc.get("earlier_id").and_then(Value::as_str).unwrap_or("").trim();
        let id = raw_id.trim_matches(['[', ']']);
        (id.len() >= 8).then(|| earlier.iter().find(|m| m.id.starts_with(id)).map(|m| m.id.clone())).flatten()
    } else {
        None
    };
    Some(Alignment { corrects_agent, already_agreed, kind, earlier_id })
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
        if routes.is_empty() { self.routes() } else { routes }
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

    /// Ask the alignment routes in order; a `kept` message's only those shown local.
    fn ask_alignment(&self, kept: bool, prompt: &str) -> Result<String, String> {
        ask(self.alignment_routes().iter().filter(|r| !kept || self.local.shown_local(r)), self.judge, prompt)
    }

    /// Run the alignment-number questions once on `new`. Returns `None` when no allowed route exists (e.g. a `kept` seat with
    /// no local alignment route), when the judge errors, or when the answer cannot be parsed, so alignment never holds up the
    /// repeat cursor.
    fn read_alignment(&self, kept: bool, new: &Message, earlier: &[&Message]) -> Option<Alignment> {
        if kept && self.alignment_routes().iter().all(|r| !self.local.shown_local(r)) {
            return None;
        }
        let prompt = build_alignment_prompt(new, earlier);
        self.ask_alignment(kept, &prompt).ok().and_then(|answer| parse_alignment(&answer, earlier))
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
    fn read(&self, kept: bool, new: &Message, earlier: &[&Message], held: &mut Vec<(String, String)>) -> Result<Read, String> {
        let prompt = build_prompt(new, earlier);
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

    /// One ledger line for one message: what was read, where it was counted, and its alignment-number classification.
    fn write_down(&self, new: &Message, outcome: &str, said: Option<&Said>, landed: Option<&Landed>, alignment: Option<&Alignment>) {
        let line = json!({"v": 1, "ts": crate::settle::prompt::now_iso(), "id": new.id, "at": new.at, "outcome": outcome,
            "subject": said.map(|s| s.subject.as_str()), "earlier": said.and_then(|s| s.earlier.as_ref()).map(|e| e.0.as_str()),
            "row": landed.map(|l| l.row.as_str()), "times": landed.map(|l| l.times),
            "how": landed.map(|l| match l.how { How::Joined => "joined", How::Opened => "opened", How::DayRow => "day-row" }),
            "corrects_agent": alignment.map(|a| a.corrects_agent),
            "already_agreed": alignment.map(|a| a.already_agreed),
            "kind": alignment.map(|a| a.kind.as_str()),
            "earlier_id": alignment.and_then(|a| a.earlier_id.as_deref())});
        crate::aftlog::append_bounded(&ledger_path(self.global_dir), format!("{line}\n").as_bytes());
    }

    fn seat_rows(record: &[u8], withdrawn: &BTreeSet<String>) -> Vec<(Option<String>, Option<String>, String)> {
        his_rows(record, withdrawn).into_iter().map(|(row, words, _)| {
            let text = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            (text("seat"), text("session"), words)
        }).collect()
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
        let name = self.record.to_string_lossy().into_owned();
        let bytes = read_regular(self.record).map_err(|e| format!("the owner's record does not read: {e}"))?;
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1) as u64;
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
        let mut all = messages(&bytes[..whole as usize], &withdrawn);
        let seat_rows = Self::seat_rows(&bytes[..whole as usize], &withdrawn);
        let kept = self.kept(&seat_rows, &all);
        let skipped = self.skipped(&seat_rows, &all);
        for n in &kept { all[*n].private = true; }
        let hosted = self.routes().iter().chain(self.alignment_routes().iter()).any(|r| !self.local.shown_local(r));
        let unreadable = self.routes().iter().all(|r| !self.local.shown_local(r));
        let from = all.partition_point(|m| m.end <= state.offset);
        let shelf = Shelf { kept, skipped, hosted, ..Shelf::new(&all) };
        let mut counted = Vec::new();
        for (n, new) in all.iter().enumerate().skip(from).take(PER_PASS) {
            if shelf.skipped.contains(&n) {
                self.write_down(new, "skipped", None, None, None);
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
            // No route may read it, now or at the next pass: passed at once and counted unread, so nothing waits behind it.
            if kept && unreadable { state.tries = TRIES; }
            let read = if kept && unreadable { Ok(Read::Unusable) } else { self.read(kept, new, &earlier, &mut state.held) };
            let done = read.and_then(|read| Ok(match read {
                Read::Yes(mut said) => match self.count(&mut said, &shelf, n).map_err(|why| format!("a repeat of his was read and not recorded: {why}"))? {
                    None => {
                        let alignment = self.read_alignment(kept, new, &earlier);
                        self.write_down(new, "one-ask", Some(&said), None, alignment.as_ref());
                        true
                    }
                    Some(landed) => {
                        let alignment = self.read_alignment(kept, new, &earlier);
                        self.write_down(new, "yes", Some(&said), Some(&landed), alignment.as_ref());
                        counted.push(landed);
                        true
                    }
                },
                Read::Unsure(mut said) => {
                    redact_private(&mut said, &shelf, n);
                    let alignment = self.read_alignment(kept, new, &earlier);
                    self.write_down(new, "unsure", Some(&said), None, alignment.as_ref());
                    true
                }
                Read::No => {
                    let alignment = self.read_alignment(kept, new, &earlier);
                    self.write_down(new, "no", None, None, alignment.as_ref());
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
                    self.write_down(new, "unread", None, None, None);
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
