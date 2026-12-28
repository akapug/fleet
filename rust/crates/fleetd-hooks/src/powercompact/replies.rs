//! "ANSWERED" IS NEVER A GUESS: an open message costs one look, a wrong answered costs the message. It takes a
//! main-thread text of `carry.check_reply_chars` or more that ends the turn the message started or arrived in
//! ([`answers`], the daily check's rule too). A shorter text that ends the turn is said as what it is, a short reply,
//! with its first words; a text with a tool call after it, a headline and `.` are no reply. "Unknown" is left for a source
//! that cannot be read, and names it. The state is kept on the message's row in the session's owner record.

use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::transcript::{compact_boundary, record_epoch, BOUNDARY_NEEDLE};
use fleetd_store::grants::pacific;
use serde_json::{json, Map, Value};

use super::owners::{OwnerReader, OwnerWord};

/// The newest owner words whose line carries the mark; 0 marks none.
pub(super) const MARKS_SETTING: &str = "compaction.powercompact_reply_marks";
/// Minimum characters in a turn-ending text for it to count as a reply to owner words.
pub(super) const REPLY_CHARS_DEFAULT: usize = 400;

/// Whether a text of `chars` characters answers; `last`: it ends its turn, no tool call follows it.
pub fn answers(chars: usize, last: bool, reply_chars: usize) -> bool {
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

/// Keep the marks of the newest `n` of `words` (newest first), and of the older ones only that he was not answered.
pub(super) fn newest_only(words: &mut [OwnerWord], n: usize) {
    for w in words.iter_mut().skip(n) {
        if matches!(w.reply, Reply::At { .. } | Reply::Unread { .. }) {
            w.reply = Reply::Unmarked;
        }
    }
}

fn open(reply: &Reply) -> bool {
    matches!(reply, Reply::Awaiting { .. } | Reply::Short { open: true, .. })
}

/// A new turn started: what the seat had not answered by now it is not seen to answer.
fn close_turns(words: &mut [OwnerWord]) {
    close_turns_not_newer(words, None);
}

/// Close open turns whose own timestamp is not strictly newer than `at` (when `Some`).
fn close_turns_not_newer(words: &mut [OwnerWord], at: Option<f64>) {
    for word in words {
        if at.is_some_and(|cut| UtcTimestamp::parse_rfc3339(&word.ts).is_some_and(|w| w.as_unix_f64() > cut)) {
            continue;
        }
        match &mut word.reply {
            Reply::Awaiting { .. } => word.reply = Reply::NoReply,
            Reply::Short { open, .. } => *open = false,
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct TurnWatch {
    boundary_at: Option<f64>,
    strict_replays: bool,
}

impl TurnWatch {
    /// Reply-only tail backfill walker (`owners::bring_up`): drops every post-boundary record with
    /// `ts <= compact_boundary.ts` even if its original pre-boundary record lies before the tail window,
    /// so an older kept-tail replay neither closes a newer open turn nor impersonates its original turn.
    pub(super) fn for_backfill() -> Self {
        Self { boundary_at: None, strict_replays: true }
    }

    fn note_boundary(&mut self, line: &str) -> bool {
        if !line.contains(BOUNDARY_NEEDLE) {
            return false;
        }
        if let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(line.trim().as_bytes()) {
            if let Some(at) = compact_boundary(&rec) {
                if let Some(cut) = at {
                    self.boundary_at = Some(cut);
                }
                return true;
            }
        }
        false
    }

    /// [`observe`] with mid-turn compaction replay filtering.
    pub(super) fn observe(&mut self, reader: &OwnerReader, line: &str, words: &mut Vec<OwnerWord>) {
        if self.note_boundary(line) {
            return;
        }
        if let Some(word) = reader.word(line) {
            let word_at = UtcTimestamp::parse_rfc3339(&word.ts).map(UtcTimestamp::as_unix_f64);
            let replay_ts = self.boundary_at.is_some_and(|cut| word_at.is_some_and(|at| at <= cut));
            // A message a compaction keeps is logged a second time past the boundary (sometimes with a new uuid):
            // it starts no turn and ends none. In a forward pass, only a copy of a word this pass already holds
            // is skipped (so an owner word of the fold in hand logged with an older timestamp still joins the
            // carry), and a replay-timestamp word never closes open turns of newer words. In a reply-only tail
            // backfill (`strict_replays`), every `ts <= boundary` word is skipped.
            if replay_ts && (self.strict_replays || words.iter().any(|w| w.ts == word.ts && w.text == word.text)) {
                return;
            }
            if !word.id.is_empty() && words.iter().rev().any(|w| w.id == word.id) {
                return;
            }
            if word.reply == (Reply::Awaiting { mid: false }) {
                if replay_ts {
                    close_turns_not_newer(words, word_at);
                } else {
                    close_turns(words);
                }
            }
            words.push(word);
            return;
        }
        if !words.iter().rev().any(|w| open(&w.reply)) {
            return;
        }
        let state = match step_inner(line, self.boundary_at) {
            Some(Step::Prompt) => return close_turns(words),
            Some(Step::Said { ts, chars, last, words }) if answers(chars, last, reader.reply_chars()) => Reply::At { ts, words },
            Some(Step::Said { ts, last: true, words, .. }) => Reply::Short { ts, words, open: true },
            Some(Step::Said { .. } | Step::Headline) | None => return,
        };
        words.iter_mut().filter(|w| open(&w.reply)).for_each(|w| w.reply = state.clone());
    }

    /// [`step`] with mid-turn compaction replay filtering.
    pub fn step(&mut self, line: &str) -> Option<Step> {
        if self.note_boundary(line) {
            return None;
        }
        step_inner(line, self.boundary_at)
    }
}

/// One transcript line of the pass over `words` (oldest first): an owner word joins them, else it may answer or end the
/// turn of those open. A line is parsed only while one is open and it can matter.
pub(super) fn observe(reader: &OwnerReader, line: &str, words: &mut Vec<OwnerWord>) {
    TurnWatch::default().observe(reader, line, words);
}

/// What a transcript line that is no owner word does to a turn.
pub enum Step {
    /// A prompt: a new turn started.
    Prompt,
    /// The seat said something; `last`: no tool call follows it.
    Said { ts: String, chars: usize, last: bool, words: String },
    /// A passive ending headline, a bare count or `.`.
    Headline,
}

/// The one reading of such a line, for the marks here, the daily check and the second-time reader (crate::secondtime).
pub fn step(line: &str) -> Option<Step> {
    step_inner(line, None)
}

fn step_inner(line: &str, replay_cut: Option<f64>) -> Option<Step> {
    let assistant = line.contains("\"assistant\"") && line.contains("\"text\"");
    let prompt = !assistant && line.contains("\"user\"") && !line.contains("\"tool_result\"");
    if !(assistant || prompt) {
        return None;
    }
    let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(line.trim().as_bytes()) else { return None };
    if replay_cut.is_some_and(|cut| record_epoch(&rec).is_some_and(|at| at <= cut)) {
        return None;
    }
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
        Some(Value::String(s)) => !s.trim_start().starts_with(super::CARRY_TAG),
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
    lines.next().is_some() || !(first == "." || first.bytes().all(|b| b.is_ascii_digit()) || fleetd_infra::statusline::is(first))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_watch_step_skips_mid_turn_compaction_replays_and_inline_carry() {
        let mut watch = TurnWatch::default();
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "timestamp": "2026-12-25T08:46:58.592Z"}).to_string();
        let carry = json!({"type": "user", "timestamp": "2026-12-25T08:46:58.552Z", "message": {"role": "user", "content": "[fleet carry, in the compaction itself] owner words"}}).to_string();
        let replayed_asst = json!({"type": "assistant", "timestamp": "2026-12-25T08:41:32.105Z", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "x".repeat(500)}]}}).to_string();
        let replayed_user = json!({"type": "user", "timestamp": "2026-12-25T08:44:09.632Z", "message": {"role": "user", "content": "<task-notification>beacon</task-notification>"}}).to_string();
        let live_reply = json!({"type": "assistant", "timestamp": "2026-12-25T08:50:11.781Z", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "y".repeat(500)}]}}).to_string();
        assert!(step(&carry).is_none(), "inline carry is never a human prompt even without a boundary");
        assert!(watch.step(&boundary).is_none());
        assert!(watch.step(&carry).is_none());
        assert!(watch.step(&replayed_asst).is_none(), "replayed assistant <= boundary must be ignored");
        assert!(watch.step(&replayed_user).is_none(), "replayed user <= boundary must be ignored");
        assert!(matches!(watch.step(&live_reply), Some(Step::Said { chars: 500, last: true, .. })));
    }

    // danger: false-green: an unseen older kept-tail replay after a boundary must not close a newer open turn or poison backfill state.
    #[test]
    fn unseen_older_replay_does_not_close_newer_turn_and_backfill_skips_it() {
        let dir = std::env::temp_dir().join(format!("g5-turnwatch-backfill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reader = OwnerReader::new(&dir);
        let newer = json!({
            "type": "user", "turnOrigin": "human", "origin": {"kind": "human"}, "promptSource": "typed",
            "sessionId": "s1", "promptId": "p-new", "uuid": "u-new", "timestamp": "2026-12-25T09:57:15.000Z",
            "isSidechain": false, "message": {"role": "user", "content": "newer question"}
        }).to_string();
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "timestamp": "2026-12-25T10:04:50.000Z"}).to_string();
        let older_replay = json!({
            "type": "user", "turnOrigin": "human", "origin": {"kind": "human"}, "promptSource": "typed",
            "sessionId": "s1", "promptId": "p-old", "uuid": "u-old-replay", "timestamp": "2026-12-25T08:00:00.000Z",
            "isSidechain": false, "message": {"role": "user", "content": "older prompt before window"}
        }).to_string();
        let reply = json!({
            "type": "assistant", "timestamp": "2026-12-25T10:12:42.000Z",
            "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "r".repeat(500)}]}
        }).to_string();

        // Forward pass: keeps unseen word for carry, but does NOT close the newer open turn.
        let mut forward = TurnWatch::default();
        let mut words = Vec::new();
        for l in [&newer, &boundary, &older_replay, &reply] {
            forward.observe(&reader, l, &mut words);
        }
        assert_eq!(words.len(), 2);
        assert!(matches!(words[0].reply, Reply::At { .. }), "newer word must still be answered: {:?}", words[0].reply);

        // Backfill pass: skips the post-boundary older replay completely so it does not impersonate its original turn.
        let mut backfill = TurnWatch::for_backfill();
        let mut bwords = Vec::new();
        for l in [&newer, &boundary, &older_replay, &reply] {
            backfill.observe(&reader, l, &mut bwords);
        }
        assert_eq!(bwords.len(), 1);
        assert_eq!(bwords[0].id, "u-new");
        assert!(matches!(bwords[0].reply, Reply::At { .. }), "{:?}", bwords[0].reply);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
