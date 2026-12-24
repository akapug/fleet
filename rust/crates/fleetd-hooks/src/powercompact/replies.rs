//! "ANSWERED" IS NEVER A GUESS: an open message costs one look, a wrong answered costs the message. It takes a
//! main-thread text of `carry.check_reply_chars` or more that ends the turn the message started or arrived in
//! ([`answers`], the daily check's rule too). A shorter text that ends the turn is said as what it is, a short reply,
//! with its first words; a text with a tool call after it, a headline and `.` are no reply. "Unknown" is left for a source
//! that cannot be read, and names it. The state is kept on the message's row in the session's owner record.

use fleetd_store::grants::pacific;
use serde_json::{json, Map, Value};

use super::owners::{OwnerReader, OwnerWord};

/// The newest owner words whose line carries the mark; 0 marks none.
pub(super) const MARKS_SETTING: &str = "compaction.powercompact_reply_marks";
/// The characters a reply takes, for the marks here and the daily check.
pub(super) const CHARS_SETTING: &str = "carry.check_reply_chars";

/// Whether a text of `chars` characters answers; `last`: it ends its turn, no tool call follows it.
pub(super) fn answers(chars: usize, last: bool, reply_chars: usize) -> bool {
    last && chars >= reply_chars
}

/// The first characters of a reply that its mark quotes.
const QUOTE_CHARS: usize = 60;

/// The state of one owner word's reply.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Reply {
    /// No state: no mark is shown.
    #[default]
    Unmarked,
    /// The source that would hold it cannot be read, and why.
    Unread { why: String },
    /// Its turn runs and the seat has ended no reply in it; `mid`: the message arrived while a turn ran.
    Awaiting { mid: bool },
    /// The turn ended without a reply.
    NoReply,
    /// The turn ended on a text too short to be taken for an answer unread; `open`: no new turn has started yet.
    Short { ts: String, words: String, open: bool },
    At { ts: String, words: String },
}

impl Reply {
    /// The row's `reply` key; None: the row has none, and reads back [`Reply::Unmarked`].
    pub(super) fn to_json(&self) -> Option<Value> {
        match self {
            Reply::Unmarked => None,
            Reply::Unread { why } => Some(json!({"unread": why})),
            Reply::Awaiting { mid } => Some(json!({"open": if *mid { "mid" } else { "turn" }})),
            Reply::NoReply => Some(json!({"none": true})),
            Reply::Short { ts, words, open } => Some(json!({"short": ts, "words": words, "open": open})),
            Reply::At { ts, words } => Some(json!({"at": ts, "words": words})),
        }
    }

    pub(super) fn of_json(v: Option<&Value>) -> Self {
        let Some(v) = v else { return Reply::Unmarked };
        let text = |k: &str| v.get(k).and_then(Value::as_str);
        let words = || text("words").unwrap_or("").to_owned();
        if let Some(ts) = text("at") {
            Reply::At { ts: ts.into(), words: words() }
        } else if let Some(ts) = text("short") {
            Reply::Short { ts: ts.into(), words: words(), open: v.get("open") == Some(&Value::Bool(true)) }
        } else if let Some(open) = text("open") {
            Reply::Awaiting { mid: open == "mid" }
        } else if v.get("none") == Some(&Value::Bool(true)) {
            Reply::NoReply
        } else {
            // `{"unread": true}` is a row saved by a read that did not look: it has no state yet, so it is looked for once.
            text("unread").map_or(Reply::Unmarked, |why| Reply::Unread { why: why.into() })
        }
    }

    /// The mark after the word's id and time, the longest first: with the reply's first words, then without them.
    pub(super) fn marks(&self) -> Vec<String> {
        let timed = |head: &str, ts: &str, words: &str| {
            let at = pacific(ts);
            let bare = format!(" [{head} {at}]");
            if words.is_empty() { vec![bare] } else { vec![format!(" [{head} {at}: {words}]"), bare] }
        };
        match self {
            Reply::Unmarked => Vec::new(),
            Reply::Unread { why } => vec![format!(" [reply unknown: {why}]")],
            Reply::Awaiting { .. } | Reply::NoReply => vec![" [not answered]".into()],
            Reply::Short { ts, words, .. } => timed("short reply only", ts, words),
            Reply::At { ts, words } => timed("answered", ts, words),
        }
    }

    /// The reply with its quoted words changed by `change`.
    pub(super) fn quoting(mut self, change: impl FnOnce(&str) -> String) -> Self {
        if let Reply::Short { words, .. } | Reply::At { words, .. } = &mut self {
            *words = change(words);
        }
        self
    }
}

/// Keep the marks of the newest `n` of `words` (newest first) only.
pub(super) fn newest_only(words: &mut [OwnerWord], n: usize) {
    words.iter_mut().skip(n).for_each(|w| w.reply = Reply::Unmarked);
}

fn open(reply: &Reply) -> bool {
    matches!(reply, Reply::Awaiting { .. } | Reply::Short { open: true, .. })
}

/// A new turn started: what the seat had not answered by now it is not seen to answer.
fn close_turns(words: &mut [OwnerWord]) {
    for word in words {
        match &mut word.reply {
            Reply::Awaiting { .. } => word.reply = Reply::NoReply,
            Reply::Short { open, .. } => *open = false,
            _ => {}
        }
    }
}

/// One transcript line of the pass over `words` (oldest first): an owner word joins them, else it may answer or end the
/// turn of those open. A line is parsed only while one is open and it can matter.
pub(super) fn observe(reader: &OwnerReader, line: &str, words: &mut Vec<OwnerWord>) {
    if let Some(word) = reader.word(line) {
        // A message a compaction keeps is logged a second time past the boundary: it starts no turn and ends none.
        if !word.id.is_empty() && words.iter().rev().any(|w| w.id == word.id) {
            return;
        }
        if word.reply == (Reply::Awaiting { mid: false }) {
            close_turns(words);
        }
        words.push(word);
        return;
    }
    if !words.iter().rev().any(|w| open(&w.reply)) {
        return;
    }
    let state = match step(line) {
        Some(Step::Prompt) => return close_turns(words),
        Some(Step::Said { ts, chars, last, words }) if answers(chars, last, reader.reply_chars()) => Reply::At { ts, words },
        Some(Step::Said { ts, last: true, words, .. }) => Reply::Short { ts, words, open: true },
        Some(Step::Said { .. } | Step::Headline) | None => return,
    };
    words.iter_mut().filter(|w| open(&w.reply)).for_each(|w| w.reply = state.clone());
}

/// What a transcript line that is no owner word does to a turn.
pub(super) enum Step {
    /// A prompt: a new turn started.
    Prompt,
    /// The seat said something; `last`: no tool call follows it.
    Said { ts: String, chars: usize, last: bool, words: String },
    /// A passive ending headline, a bare count or `.`.
    Headline,
}

/// The one reading of such a line, for the marks here and the daily check.
pub(super) fn step(line: &str) -> Option<Step> {
    let assistant = line.contains("\"assistant\"") && line.contains("\"text\"");
    let prompt = !assistant && line.contains("\"user\"") && !line.contains("\"tool_result\"");
    if !(assistant || prompt) {
        return None;
    }
    let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(line.trim().as_bytes()) else { return None };
    let flagged = |k: &str| rec.get(k).is_some_and(crate::facts::truthy);
    if ["isSidechain", "isMeta", "isSynthetic", "isCompactSummary", "isApiErrorMessage", "agentId"].into_iter().any(flagged) {
        return None;
    }
    let message = rec.get("message").and_then(Value::as_object);
    match rec.get("type").and_then(Value::as_str) {
        Some("user") if is_prompt(message) => Some(Step::Prompt),
        Some("assistant") => said(&rec, message),
        _ => None,
    }
}

fn is_prompt(message: Option<&Map<String, Value>>) -> bool {
    match message.and_then(|m| m.get("content")) {
        Some(Value::String(_)) => true,
        Some(Value::Array(items)) => !items.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")),
        _ => false,
    }
}

fn said(rec: &Map<String, Value>, message: Option<&Map<String, Value>>) -> Option<Step> {
    let message = message.filter(|m| m.get("model").and_then(Value::as_str) != Some("<synthetic>"))?;
    let text = message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return None;
    }
    if !is_reply(&text) {
        return Some(Step::Headline);
    }
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    Some(Step::Said {
        words: first.chars().take(QUOTE_CHARS).collect(),
        ts: rec.get("timestamp").and_then(Value::as_str).unwrap_or("").to_string(),
        chars: text.chars().count(),
        // A record without a stop reason is not known to end its turn.
        last: matches!(message.get("stop_reason").and_then(Value::as_str), Some("end_turn" | "stop_sequence" | "max_tokens")),
    })
}

/// Text that says something: not empty, `.`, a bare count or a passive ending headline.
fn is_reply(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else { return false };
    lines.next().is_some() || !(first == "." || first.bytes().all(|b| b.is_ascii_digit()) || headline(first))
}

/// `ACL<n> // ...`, the passive turn's ending.
fn headline(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("ACL") else { return false };
    let rest = rest.trim_start();
    let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    after.len() < rest.len() && after.trim_start().starts_with("//")
}
