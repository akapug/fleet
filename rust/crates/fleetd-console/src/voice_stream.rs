
use crate::voice_front::FrontConfig;
use fleetd_infra::time::Deadline;
use serde_json::Value;
use std::collections::BinaryHeap;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Max concurrent LLM calls on the voice line (Contract §2b: 4 chats at once -> at most 3 asks).
const MAX_CONCURRENT_LLM: usize = 3;
/// Total stream budget after the first finished sentence lands (Contract §2: 20 s for the whole).
pub(crate) const TOTAL_STREAM_TIMEOUT_S: f64 = 20.0;
/// Maximum `@look` directives accepted per model turn (Contract §1).
pub(crate) const MAX_LOOKS_PER_TURN: usize = 3;
/// Maximum `@ask` directives accepted per model turn (Contract §0c).
pub(crate) const MAX_ASKS_PER_TURN: usize = 3;
/// Maximum `@pass` directives accepted per model turn (Contract §1).
pub(crate) const MAX_PASSES_PER_TURN: usize = 1;
/// One answer read to him ends after so many sentences or words, whichever comes first; a sentence begun is spoken whole.
const MAX_SPOKEN_SENTENCES: usize = 3;
const MAX_SPOKEN_WORDS: usize = 60;
/// The question to him that ends a longer answer is still asked, when it is this short.
const MAX_CLOSING_QUESTION_WORDS: usize = 20;
/// Said where an answer that came back was cut; the call keeps the rest.
pub(crate) const MORE_LINE: &str = "There is more, say go on.";

/// Priority class for LLM calls on the voice line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LlmPriority {
    /// Owner's live spoken turn — newest sequence number goes first.
    OwnerTurn(u64),
    /// Returning look-up or follow-up summarization.
    LookupFollowup(u64),
    /// 1-token prefix warm when a call opens (never delays a real turn).
    Warm,
}

impl LlmPriority {
    fn rank(self) -> (u8, u64) {
        match self {
            Self::OwnerTurn(seq) => (3, seq),
            Self::LookupFollowup(seq) => (2, seq),
            Self::Warm => (1, 0),
        }
    }
}

/// Every voice LLM request (turns, look-up follow-ups, warm) says that a person waits for it: RFC 9218's request header.
pub(crate) fn llm_request_target(cfg: &FrontConfig, _priority: LlmPriority) -> (String, Vec<(String, String)>) {
    (crate::voice_front::chat_completions_url(&cfg.url), vec![("Priority".to_owned(), "u=0".to_owned())])
}

#[derive(Eq, PartialEq)]
struct WaitEntry {
    rank: (u8, u64),
    ticket: u64,
}

impl Ord for WaitEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank.cmp(&other.rank).then_with(|| other.ticket.cmp(&self.ticket))
    }
}

impl PartialOrd for WaitEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct GateState {
    in_flight: usize,
    next_ticket: u64,
    waiters: BinaryHeap<WaitEntry>,
}

/// Bounded concurrency semaphore (at most 3 in-flight LLM requests, highest priority / newest
/// owner turn admitted first).
pub(crate) struct LlmGate {
    state: Mutex<GateState>,
    cv: Condvar,
}

pub(crate) struct LlmPermit<'a> {
    gate: &'a LlmGate,
}

impl Drop for LlmPermit<'_> {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        s.in_flight = s.in_flight.saturating_sub(1);
        self.gate.cv.notify_all();
    }
}

impl LlmGate {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                in_flight: 0,
                next_ticket: 1,
                waiters: BinaryHeap::new(),
            }),
            cv: Condvar::new(),
        }
    }

    /// Acquire one of the 3 LLM slots, waiting up to `timeout` in priority order.
    pub(crate) fn acquire(&self, priority: LlmPriority, timeout: Duration) -> Option<LlmPermit<'_>> {
        let deadline = Deadline::after(timeout)?;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.in_flight < MAX_CONCURRENT_LLM && s.waiters.is_empty() {
            s.in_flight += 1;
            return Some(LlmPermit { gate: self });
        }
        let ticket = s.next_ticket;
        s.next_ticket += 1;
        let rank = priority.rank();
        s.waiters.push(WaitEntry { rank, ticket });
        loop {
            if s.in_flight < MAX_CONCURRENT_LLM
                && s.waiters.peek().is_some_and(|top| top.ticket == ticket)
            {
                s.waiters.pop();
                s.in_flight += 1;
                // The next in line looked before this one left it, and nobody else tells it that a place is free.
                self.cv.notify_all();
                return Some(LlmPermit { gate: self });
            }
            let rem = deadline.remaining();
            if rem.is_zero() {
                s.waiters.retain(|w| w.ticket != ticket);
                self.cv.notify_all();
                return None;
            }
            let (guard, _) = self.cv.wait_timeout(s, rem).unwrap_or_else(|e| e.into_inner());
            s = guard;
        }
    }

    /// Try to acquire without waiting (used by background warm so it never queues behind real turns).
    pub(crate) fn try_acquire(&self) -> Option<LlmPermit<'_>> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.in_flight < MAX_CONCURRENT_LLM && s.waiters.is_empty() {
            s.in_flight += 1;
            Some(LlmPermit { gate: self })
        } else {
            None
        }
    }
}

/// Parsed `@look` directive kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LookKind {
    Landed,
    Tasks,
    Lead,
    Said,
    Agents,
}

impl LookKind {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Landed => "landed",
            Self::Tasks => "tasks",
            Self::Lead => "lead",
            Self::Said => "said",
            Self::Agents => "agents",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LookCmd {
    pub kind: LookKind,
    pub arg: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PassCmd {
    pub target: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AskCmd {
    pub target: String,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Directive {
    Look(LookCmd),
    Ask(AskCmd),
    Pass(PassCmd),
    Quiet,
}

/// Events emitted incrementally by [`TalkStreamParser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StreamEvent {
    Sentence(String),
    Directive(Directive),
}

/// Incremental parser for plain-text-first + `@` directive streaming output.
///
/// - Strips `<think>...</think>` blocks if a model emits them despite thinking-off knobs.
/// - Holds back any line starting with `@` (or leading whitespace at line start) until `\n` or EOF
///   so partial `@loo` / `@pas` tokens are NEVER spoken.
/// - Emits finished sentences the moment a sentence boundary arrives.
/// - Parses sloppy `@look` / `@pass` lines (`PROJECT|`, `SEAT|`, `project: seat`), enforces
///   at most 3 `@look` and 1 `@pass`, and silently drops unknown `@` lines.
pub(crate) struct TalkStreamParser {
    in_think: bool,
    think_buf: String,
    at_line_start: bool,
    holding_at_line: bool,
    holding_fence: bool,
    json_skip: fleetd_infra::json::JsonObjectSkipper,
    saw_json: bool,
    saw_self_talk: bool,
    unsure: bool,
    somebody_named: bool,
    line_buf: String,
    spoken_buf: String,
    look_count: usize,
    ask_count: usize,
    pass_count: usize,
}

impl TalkStreamParser {
    pub(crate) fn new() -> Self {
        Self {
            in_think: false,
            think_buf: String::new(),
            at_line_start: true,
            holding_at_line: false,
            holding_fence: false,
            json_skip: fleetd_infra::json::JsonObjectSkipper::default(),
            saw_json: false,
            saw_self_talk: false,
            unsure: false,
            somebody_named: false,
            line_buf: String::new(),
            spoken_buf: String::new(),
            look_count: 0,
            ask_count: 0,
            pass_count: 0,
        }
    }

    pub(crate) fn saw_json(&self) -> bool {
        self.saw_json
    }

    /// The model talked to itself, and none of it was spoken.
    pub(crate) fn saw_self_talk(&self) -> bool {
        self.saw_self_talk
    }

    /// What it told itself is that it does not know what he means.
    pub(crate) fn unsure(&self) -> bool {
        self.unsure
    }

    pub(crate) fn push(&mut self, chunk: &str, out: &mut Vec<StreamEvent>) {
        if chunk.is_empty() {
            return;
        }
        // Filter <think>...</think> blocks cleanly even across chunk boundaries.
        let filtered = self.filter_think(chunk);
        for ch in filtered.chars() {
            if self.holding_fence {
                if ch == '\n' {
                    self.holding_fence = false;
                    self.at_line_start = true;
                    self.line_buf.clear();
                }
                continue;
            }
            if self.json_skip.active() {
                if self.json_skip.step(ch) {
                    self.at_line_start = true;
                    self.line_buf.clear();
                }
                continue;
            }
            if self.holding_at_line {
                if ch == '\n' {
                    let raw = std::mem::take(&mut self.line_buf);
                    self.holding_at_line = false;
                    self.at_line_start = true;
                    self.emit_directive(&raw, out);
                } else {
                    self.line_buf.push(ch);
                }
                continue;
            }

            if self.at_line_start {
                if ch == '\n' {
                    self.line_buf.clear();
                    self.flush_line_break_sentence(out);
                    continue;
                }
                if ch == ' ' || ch == '\t' || ch == '\r' {
                    self.line_buf.push(ch);
                    continue;
                }
                if ch == '`' && self.line_buf.trim().chars().all(|c| c == '`') {
                    self.line_buf.push('`');
                    if self.line_buf.trim() == "```" {
                        self.holding_fence = true;
                        self.at_line_start = false;
                        self.line_buf.clear();
                    }
                    continue;
                }
                if ch == '@' {
                    // Flush any finished speech sitting before this directive line.
                    self.flush_remaining_speech(out);
                    self.line_buf.clear();
                    self.line_buf.push('@');
                    self.holding_at_line = true;
                    self.at_line_start = false;
                    continue;
                }
                if ch == '{' {
                    self.flush_remaining_speech(out);
                    self.line_buf.clear();
                    self.json_skip.start();
                    self.saw_json = true;
                    self.at_line_start = false;
                    continue;
                }
                // Not an `@`, fence, or JSON line: flush any held leading whitespace/backticks into spoken buffer.
                self.at_line_start = false;
                if !self.line_buf.is_empty() {
                    let held = std::mem::take(&mut self.line_buf);
                    if held.trim().is_empty() {
                        if !self.spoken_buf.is_empty() && !self.spoken_buf.ends_with(' ') {
                            self.spoken_buf.push(' ');
                        }
                    } else {
                        for hc in held.chars() {
                            self.push_spoken_char(hc, out);
                        }
                    }
                }
                self.push_spoken_char(ch, out);
                continue;
            }

            if ch == '\n' {
                self.at_line_start = true;
                self.flush_line_break_sentence(out);
                continue;
            }
            if ch == '@' && self.spoken_buf.trim().is_empty() {
                self.spoken_buf.clear();
                self.line_buf.clear();
                self.line_buf.push('@');
                self.holding_at_line = true;
                continue;
            }
            if ch == '{' && self.spoken_buf.trim().is_empty() {
                self.spoken_buf.clear();
                self.json_skip.start();
                self.saw_json = true;
                continue;
            }
            self.push_spoken_char(ch, out);
        }
    }

    pub(crate) fn finish(&mut self, out: &mut Vec<StreamEvent>) {
        if !self.in_think && !self.think_buf.is_empty() {
            let rem = std::mem::take(&mut self.think_buf);
            if !self.json_skip.active() && !self.holding_fence {
                for ch in rem.chars() {
                    if !self.holding_at_line && ch != '\n' {
                        self.push_spoken_char(ch, out);
                    }
                }
            }
        }
        if self.holding_at_line {
            let raw = std::mem::take(&mut self.line_buf);
            self.holding_at_line = false;
            self.emit_directive(&raw, out);
        }
        if !self.json_skip.active() {
            self.flush_remaining_speech(out);
        } else {
            self.spoken_buf.clear();
        }
    }

    fn filter_think(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        self.think_buf.push_str(chunk);
        loop {
            if self.in_think {
                if let Some(pos) = self.think_buf.find("</think>") {
                    self.think_buf.drain(..pos + 8);
                    self.in_think = false;
                    continue;
                }
                // Keep at most 7 trailing bytes in case `</think>` spans chunks.
                if self.think_buf.len() > 7 {
                    let drop_to = self.think_buf.floor_char_boundary(self.think_buf.len() - 7);
                    self.think_buf.drain(..drop_to);
                }
                break;
            }
            if let Some(pos) = self.think_buf.find("<think>") {
                out.push_str(&self.think_buf[..pos]);
                self.think_buf.drain(..pos + 7);
                self.in_think = true;
                continue;
            }
            // Hold back a potential partial `<think` tag at the very end.
            let hold = partial_tag_suffix(&self.think_buf, "<think>");
            let emit_end = self.think_buf.len() - hold;
            if emit_end > 0 {
                out.push_str(&self.think_buf[..emit_end]);
                self.think_buf.drain(..emit_end);
            }
            break;
        }
        out
    }

    fn push_spoken_char(&mut self, ch: char, out: &mut Vec<StreamEvent>) {
        // If the previous char was sentence-ending punctuation and now whitespace arrives, emit!
        if ch.is_whitespace() && self.ends_with_sentence_punct() {
            let raw = std::mem::take(&mut self.spoken_buf);
            self.emit_cleaned_sentence(&raw, out);
            return;
        }
        self.spoken_buf.push(ch);
    }

    fn flush_line_break_sentence(&mut self, out: &mut Vec<StreamEvent>) {
        if self.ends_with_sentence_punct() {
            let raw = std::mem::take(&mut self.spoken_buf);
            self.emit_cleaned_sentence(&raw, out);
        } else if !self.spoken_buf.is_empty() && !self.spoken_buf.ends_with(' ') {
            self.spoken_buf.push(' ');
        }
    }

    fn flush_remaining_speech(&mut self, out: &mut Vec<StreamEvent>) {
        if self.spoken_buf.trim().is_empty() {
            self.spoken_buf.clear();
            return;
        }
        let raw = std::mem::take(&mut self.spoken_buf);
        // Handle any embedded `@look` / `@pass` that a sloppy model appended on the same line.
        if let Some((before, at_rest)) = split_inline_directive(&raw) {
            if !before.trim().is_empty() {
                self.emit_cleaned_sentence(before, out);
            }
            self.emit_directive(at_rest, out);
            return;
        }
        self.emit_cleaned_sentence(&raw, out);
    }

    fn ends_with_sentence_punct(&self) -> bool {
        let trimmed = self.spoken_buf.trim_end_matches(['"', '\'', ')', ']']);
        let Some(last) = trimmed.chars().last() else {
            return false;
        };
        if !matches!(last, '.' | '?' | '!') {
            return false;
        }
        // Require at least two alphanumeric chars before punctuation so bare "." or "1." doesn't emit.
        let alpha_count = trimmed.chars().filter(|c| c.is_alphanumeric()).count();
        if alpha_count < 2 {
            return false;
        }
        if last == '.' {
            // Avoid splitting common abbreviations like "Mr.", "Dr.", "Ms.", "vs.", "etc.".
            let word = trimmed
                .trim_end_matches('.')
                .rsplit(|c: char| !c.is_ascii_alphabetic())
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(word.as_str(), "mr" | "mrs" | "ms" | "dr" | "st" | "vs" | "eg" | "ie") {
                return false;
            }
            // Avoid splitting numbered list prefixes like "1."
            if trimmed.trim_end_matches('.').chars().all(|c| c.is_ascii_digit() || c.is_whitespace()) {
                return false;
            }
        }
        true
    }

    fn emit_cleaned_sentence(&mut self, raw: &str, out: &mut Vec<StreamEvent>) {
        if looks_like_json(raw) {
            self.saw_json = true;
            return;
        }
        let cleaned = clean_spoken_talk(raw);
        if is_self_talk(&cleaned, self.somebody_named) {
            let norm = format!(" {} ", crate::voice_call::normalize_sentence(&cleaned));
            self.saw_self_talk = true;
            self.unsure |= [
                " clarif", " unclear ", " ambiguous ", " not sure ", " dont know ",
                " what that refers", " what this refers", " what it refers",
                " what he means", " what the owner means", " what the user means",
            ]
            .iter()
            .any(|w| norm.contains(w));
            return;
        }
        if !cleaned.is_empty() {
            let padded = format!(" {} ", cleaned.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), " "));
            self.somebody_named |= [" lead ", " leads ", " agent ", " agents ", " expert ", " experts ", " worker ", " workers ", " seat ", " seats "]
                .iter()
                .any(|w| padded.contains(w));
            out.push(StreamEvent::Sentence(cleaned));
        }
    }

    fn emit_directive(&mut self, raw: &str, out: &mut Vec<StreamEvent>) {
        let Some(dir) = parse_directive_line(raw) else {
            return;
        };
        match dir {
            Directive::Look(cmd) => {
                if self.look_count < MAX_LOOKS_PER_TURN {
                    self.look_count += 1;
                    out.push(StreamEvent::Directive(Directive::Look(cmd)));
                }
            }
            Directive::Ask(cmd) => {
                if self.ask_count < MAX_ASKS_PER_TURN {
                    self.ask_count += 1;
                    out.push(StreamEvent::Directive(Directive::Ask(cmd)));
                }
            }
            Directive::Pass(cmd) => {
                if self.pass_count < MAX_PASSES_PER_TURN {
                    self.pass_count += 1;
                    out.push(StreamEvent::Directive(Directive::Pass(cmd)));
                }
            }
            Directive::Quiet => {
                out.push(StreamEvent::Directive(Directive::Quiet));
            }
        }
    }
}

fn split_inline_directive(raw: &str) -> Option<(&str, &str)> {
    for needle in [" @look ", " @pass ", " @ask "] {
        if let Some(pos) = raw.find(needle) {
            return Some((&raw[..pos], raw[pos + 1..].trim()));
        }
    }
    None
}

fn partial_tag_suffix(s: &str, tag: &str) -> usize {
    let max = tag.len().saturating_sub(1).min(s.len());
    for len in (1..=max).rev() {
        if s.ends_with(&tag[..len]) {
            return len;
        }
    }
    0
}

/// Parse one `@...` line, tolerating Qwen4's sloppy placeholders (Contract §0d #1):
/// strips `PROJECT|`, `SEAT|`, `WORDS:`, colons, and drops unknown `@` lines.
pub(crate) fn parse_directive_line(raw: &str) -> Option<Directive> {
    let line = raw.trim().trim_start_matches('`').trim_end_matches('`').trim();
    let rest = line.strip_prefix('@')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let verb = parts.next()?.trim().trim_end_matches(':').to_ascii_lowercase();
    let tail = parts.next().unwrap_or("").trim();

    match verb.as_str() {
        "look" => {
            let mut lparts = tail.splitn(2, char::is_whitespace);
            let sub = lparts.next()?.trim().trim_end_matches(':').to_ascii_lowercase();
            let raw_arg = lparts.next().unwrap_or("").trim();
            let arg = clean_directive_arg(raw_arg);
            let kind = match sub.as_str() {
                "landed" | "lands" | "land" => LookKind::Landed,
                "tasks" | "task" | "work" => LookKind::Tasks,
                "lead" | "leads" | "headline" | "headlines" => LookKind::Lead,
                "said" | "chat" | "rooms" | "search" => LookKind::Said,
                "agents" | "agent" | "seats" | "seat" | "who" => LookKind::Agents,
                _ => return None,
            };
            let final_arg = if arg.is_empty() && matches!(kind, LookKind::Landed | LookKind::Agents | LookKind::Lead) {
                "all".to_owned()
            } else if arg.is_empty() {
                return None;
            } else {
                arg
            };
            Some(Directive::Look(LookCmd { kind, arg: final_arg }))
        }
        "ask" => {
            if tail.is_empty() {
                return None;
            }
            let cleaned = strip_placeholder_prefix(tail);
            let (target, question) = split_target_and_reason(&cleaned);
            if target.is_empty() || question.is_empty() {
                return None;
            }
            Some(Directive::Ask(AskCmd {
                target: target.trim_start_matches('@').to_owned(),
                question,
            }))
        }
        "pass" => {
            if tail.is_empty() {
                return None;
            }
            // Handle sloppy `SEAT|fleet-demohc-expert reason` or `project-a: project-a-lead reason`.
            let cleaned = strip_placeholder_prefix(tail);
            let (target, reason) = split_target_and_reason(&cleaned);
            if target.is_empty() {
                return None;
            }
            Some(Directive::Pass(PassCmd {
                target: target.trim_start_matches('@').to_owned(),
                reason,
            }))
        }
        // A fault he tells of names no addressee: the front finds the keeper of that part.
        "fault" if !tail.is_empty() => Some(Directive::Pass(PassCmd { target: "fault".to_owned(), reason: strip_placeholder_prefix(tail) })),
        "quiet" => Some(Directive::Quiet),
        // Any other @ line (including unknown commands or future @ask in half-1) is dropped, never spoken.
        _ => None,
    }
}

fn strip_placeholder_prefix(s: &str) -> String {
    let mut cur = s.trim();
    for pfx in ["PROJECT|", "project|", "SEAT|", "seat|", "WORDS|", "words|", "PROJECT:", "SEAT:", "WORDS:"] {
        if let Some(rest) = cur.strip_prefix(pfx) {
            cur = rest.trim();
        }
    }
    cur.to_owned()
}

fn clean_directive_arg(raw: &str) -> String {
    let s = strip_placeholder_prefix(raw);
    // Strip surrounding quotes/brackets and reject flag-looking prefixes (`--foo` -> `foo`).
    let unquoted = s
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '<' | '>' | '[' | ']'))
        .trim();
    // Collapse `project: seat` or `PROJECT|all` leftovers.
    let stripped = if let Some((_, rhs)) = unquoted.split_once('|') {
        if unquoted.starts_with("PROJECT") || unquoted.starts_with("SEAT") {
            rhs.trim()
        } else {
            unquoted
        }
    } else {
        unquoted
    };
    stripped.trim_start_matches('-').trim().to_owned()
}

fn split_target_and_reason(cleaned: &str) -> (String, String) {
    let mut toks = cleaned.split_whitespace();
    let Some(first) = toks.next() else {
        return (String::new(), String::new());
    };
    let first_clean = first.trim_end_matches(':');
    // Handle `project-a: project-a-lead check release` -> take the seat name!
    if first.ends_with(':') {
        if let Some(second) = toks.next() {
            let reason = toks.collect::<Vec<_>>().join(" ");
            return (second.trim_end_matches(':').to_owned(), reason);
        }
    }
    let reason = toks.collect::<Vec<_>>().join(" ");
    (first_clean.to_owned(), reason)
}

/// True when a model output fragment looks like raw JSON rather than spoken prose.
pub(crate) fn looks_like_json(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('{') && (t.contains(':') || t.contains('"') || t.ends_with('}')) {
        return true;
    }
    if t.starts_with('[') && t.ends_with(']') && (t.contains("{\"") || t.contains("\":")) {
        return true;
    }
    ["\"action\":", "\"target_seat\":", "\"say\":", "\"confidence\":", "\"tool\":"]
        .iter()
        .any(|k| t.contains(k))
}

/// Words of the model to itself: about him as "the owner", or about what it has to do next. He never hears them. Only the
/// beginning of a sentence decides, so that "the owner of the repository" and "I need to know which one" are said.
/// `somebody_named`: an agent was named before in this answer, so "he" may be that one.
pub(crate) fn is_self_talk(sentence: &str, somebody_named: bool) -> bool {
    const LEAD_INS: &[&str] = &["so ", "okay ", "ok ", "hmm ", "well ", "now ", "and ", "but ", "since ", "because ", "here ", "it seems ", "it looks like ", "it sounds like ", "i think ", "i see "];
    const ADVERBS: &[&str] = &["just ", "also ", "now ", "still ", "probably ", "likely "];
    const DOES: &[&str] = &["is asking ", "is referring ", "is saying ", "seems to ", "wants me ", "wants to know "];
    const OWNER_DOES: &[&str] = &["wants ", "asks ", "asked ", "means ", "refers ", "would like ", "is looking for ", "seems ", "is requesting ", "is telling ", "is talking "];
    const MUST: &[&str] = &["i need to ", "i should ", "i must ", "i have to ", "i will need to ", "ill need to "];
    const TASK: &[&str] = &[
        "clarify what ", "clarify which ", "clarify the request", "clarify the question", "clarify this request", "clarify before ",
        "respond briefly", "respond concisely", "respond directly", "respond in ", "respond to the owner", "respond to the user", "respond to the request", "respond to the question",
        "reply briefly", "reply concisely", "reply directly", "reply in ", "reply to the owner", "reply to the user", "reply to the request", "reply to the question",
        "answer briefly", "answer concisely", "answer directly", "answer in ", "answer the owner", "answer the user", "answer the request", "answer the question",
        "ask for clarification ", "keep it short ", "keep it brief ", "keep this short ", "keep my answer ", "be concise ", "be brief ", "not invent ",
    ];
    const ABOUT_HIM: &[&str] = &[" he means ", " he wants ", " he is asking ", " he refers ", " ask him ", " tell him ", " answer him "];
    const ABOUT_OWNER: &[&str] = &[" the owner means ", " the owner wants ", " the owner is ", " ask the owner ", " ask the user ", " the user means ", " the user wants ", " the user is asking "];
    const BARE_REFERS: &[&str] = &[" what that refers to ", " what this refers to ", " what it refers to "];
    const THINKS: &[&str] = &["", "about what ", "step by step ", "this through "];
    const INSTRUCTED: &[&str] = &["my instructions ", "the instructions say ", "according to my instructions ", "according to the instructions "];
    const UNCLEAR: &[&str] = &["the request is unclear ", "the request is ambiguous ", "the question is unclear ", "the question is ambiguous "];

    let expanded = sentence.to_lowercase().replace('\u{2019}', "'").replace("he's ", "he is ").replace("it's ", "it is ").replace("owner's asking", "owner is asking");
    let words = format!("{} ", crate::voice_call::normalize_sentence(&expanded));
    let mut said = words.as_str();
    while let Some(rest) = LEAD_INS.iter().find_map(|l| said.strip_prefix(l)) {
        said = rest;
    }
    let whole = format!(" {said}");
    // Any sentence addressing him as "you"/"your" is spoken to him, never self-talk.
    if [" you ", " your ", " youre ", " youve ", " youll "].iter().any(|w| whole.contains(w)) {
        return false;
    }
    let starts = |rest: &str, list: &[&str]| list.iter().any(|p| rest.starts_with(p));
    let does = |rest: &str| ADVERBS.iter().find_map(|a| rest.strip_prefix(a)).unwrap_or(rest).to_owned();
    if let Some(rest) = said.strip_prefix("the owner ").map(does) {
        return starts(&rest, DOES) || starts(&rest, OWNER_DOES);
    }
    if let Some(rest) = said.strip_prefix("the user ").map(does) {
        return starts(&rest, DOES);
    }
    if let Some(rest) = said.strip_prefix("he ").map(does) {
        return !somebody_named && (starts(&rest, DOES) || rest.starts_with("means "));
    }
    if let Some(rest) = said.strip_prefix("let me think ") {
        return THINKS.iter().any(|t| if t.is_empty() { rest.is_empty() } else { rest.starts_with(t) });
    }
    // Something to be settled with somebody else: speech.
    if whole.contains(" with the ") {
        return false;
    }
    let of_him = ABOUT_OWNER.iter().any(|p| whole.contains(p))
        || BARE_REFERS.iter().any(|p| whole.ends_with(p))
        || (!somebody_named && ABOUT_HIM.iter().any(|p| whole.contains(p)));
    if let Some(rest) = MUST.iter().find_map(|m| said.strip_prefix(m)) {
        return of_him || starts(rest, TASK);
    }
    let unsure = said.starts_with("im not sure ")
        || said.starts_with("i am not sure ")
        || said.starts_with("i dont know ")
        || said.starts_with("i do not know ")
        || said.starts_with("it is unclear ")
        || said.starts_with("it is not clear ");
    (unsure && of_him) || starts(said, INSTRUCTED) || starts(said, UNCLEAR)
}

/// A question back to him about what he means: then nobody else is asked for the same words.
pub(crate) fn asks_what_he_means(sentence: &str) -> bool {
    const BACK: &[&str] = &[
        " could you clarify ", " can you clarify ", " please clarify ", " what do you mean ", " what are you referring ", " not sure what you mean ",
        " dont know what you mean ", " which one do you mean ", " could you tell me which ", " can you tell me which ",
        " what should i ", " what exactly should i ",
    ];
    const WHICH_YOU: &[&str] = &[
        " you mean ", " you want ", " you are referring ", " youre referring ",
        " you meant ", " you asked ", " you are asking ", " youre asking ", " you are talking ", " youre talking ",
    ];
    let norm = format!(" {} ", crate::voice_call::normalize_sentence(sentence));
    if BACK.iter().any(|b| norm.contains(b)) {
        return true;
    }
    (norm.contains(" not sure which ") || norm.contains(" dont know which "))
        && WHICH_YOU.iter().any(|w| norm.contains(w))
}

/// An offer to do what he has already asked for ("I can ask if you want me to"), or a denial of it: its row goes out.
pub(crate) fn offers_to_ask(sentence: &str) -> bool {
    let norm = format!(" {} ", crate::voice_call::normalize_sentence(sentence));
    [" want me to ", " would you like me to ", " like me to ", " shall i ", " i can pass ", " i cant ask ", " i cannot ask ", " outside what i cover "].iter().any(|o| norm.contains(o))
}

/// Clean spoken text for TTS (Contract §1): strip markdown, bullet/numbered list prefixes,
/// code fences, JSON payloads, and IDs of 8 or more hex digits, without clipping long sentences.
pub(crate) fn clean_spoken_talk(raw: &str) -> String {
    if looks_like_json(raw) {
        return String::new();
    }
    let mut text = raw.replace("```", " ");
    text = text.replace('`', "");
    text = text.replace("**", "");
    text = text.replace("__", "");
    // Strip leading markdown headings or list bullets (`# `, `- `, `* `, `1. `).
    let mut lines_out = Vec::new();
    for line in text.lines() {
        let mut t = line.trim();
        t = t.trim_start_matches('#').trim();
        if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| t.strip_prefix("• ")) {
            t = rest.trim();
        } else {
            let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() && digits.len() <= 3 {
                if let Some(rest) = t[digits.len()..].strip_prefix(". ").or_else(|| t[digits.len()..].strip_prefix(") ")) {
                    t = rest.trim();
                }
            }
        }
        if !t.is_empty() {
            lines_out.push(t.to_owned());
        }
    }
    let joined = lines_out.join(" ");
    // Strip standalone hex IDs of 8 or more hex digits (e.g. commit SHAs, row IDs) while keeping ordinary words.
    let mut words_out = Vec::new();
    for tok in joined.split_whitespace() {
        let core = tok.trim_matches(|c: char| !c.is_alphanumeric());
        if is_long_hex_id(core) {
            continue;
        }
        // Also strip italic single `*word*` and trailing `-gen<N>` internal version suffixes.
        let mut clean_tok = tok.replace('*', "");
        if let Some((stem, tail)) = clean_tok.rsplit_once("-gen") {
            if !stem.is_empty() && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                clean_tok = stem.to_owned();
            }
        }
        if !clean_tok.is_empty() {
            words_out.push(clean_tok);
        }
    }
    words_out.join(" ").trim().to_owned()
}

fn is_long_hex_id(core: &str) -> bool {
    if core.len() < 8 {
        return false;
    }
    if !core.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    // Must contain at least one digit (avoid stripping real English words made of a-f like "feedback" / "defaced").
    let has_digit = core.bytes().any(|b| b.is_ascii_digit());
    let has_hex_letter = core.bytes().any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
    has_digit && (has_hex_letter || core.len() >= 10)
}

/// Detect a sentence cut off mid-thought (Contract §0e #4, Turn 15):
/// `"And just making sure any changes I'm requesting are being"`.
pub(crate) fn is_cut_sentence(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Explicit trailing punctuation that clearly indicates mid-thought.
    if trimmed.ends_with(',')
        || trimmed.ends_with(';')
        || trimmed.ends_with(':')
        || trimmed.ends_with('—')
        || trimmed.ends_with('-')
        || trimmed.ends_with("...")
    {
        return true;
    }
    let ends_terminal = trimmed.ends_with('.') || trimmed.ends_with('?') || trimmed.ends_with('!');
    // "... twelve hours or so" is an end, though it ends like half of one.
    let norm = format!(" {}", crate::voice_call::normalize_sentence(trimmed));
    if [" or so", " and so on", " and so forth", " or not", " or something"].iter().any(|end| norm.ends_with(end)) {
        return false;
    }
    let last_word = trimmed
        .trim_end_matches(|c: char| !c.is_alphanumeric() && c != '\'')
        .split_whitespace()
        .last()
        .unwrap_or("")
        .to_ascii_lowercase();
    if last_word.is_empty() {
        return false;
    }
    // Words that ALWAYS demand a following word even if STT appended a period.
    const STRICT_DANGLING: &[&str] = &[
        "being", "the", "a", "an", "and", "or", "but", "because", "of", "with", "my", "your",
        "our", "their", "into", "from", "which", "whether", "unless", "although", "while",
    ];
    if STRICT_DANGLING.contains(&last_word.as_str()) {
        return true;
    }
    if ends_terminal {
        return false;
    }
    // Unpunctuated utterance ending on a continuation / auxiliary / preposition word.
    const UNPUNCT_DANGLING: &[&str] = &[
        "are", "is", "was", "were", "be", "been", "am", "to", "that", "who", "in", "on", "for",
        "by", "about", "at", "as", "his", "her", "this", "these", "those", "have", "has", "had",
        "will", "would", "should", "could", "can", "may", "might", "must", "if", "when", "so",
        "just", "also", "still", "not", "very", "really", "trying", "getting", "making", "going",
        "asking", "telling", "wanting",
    ];
    UNPUNCT_DANGLING.contains(&last_word.as_str())
}

/// With one of these it is no small talk, and what a microphone heard is about our work.
pub(crate) const WORK_CUES: &[&str] = &[
    "ask", "tell", "fix", "check", "pause", "stop", "start", "restart", "deploy", "release",
    "build", "merge", "land", "bug", "broken", "fail", "failed", "failing", "error", "quiet",
    "loud", "volume", "change", "update", "readme", "lead", "agent", "seat", "claude", "neon",
    "codex", "gemini", "task", "ticket", "queue", "why", "what", "how", "when", "who", "where",
    // What he wishes of our pages and programs without a name.
    "page", "screen", "button", "font", "site", "server", "slow", "test", "run", "code", "status", "report", "project",
];

/// Deterministic guard (Contract §5 & Fault #1 from 9:44 PM): pure greetings, thanks, or call
/// checks MUST NEVER wake an agent via `@pass`.
pub(crate) fn is_pure_small_talk(utterance: &str) -> bool {
    let norm = crate::voice_call::normalize_sentence(utterance);
    if norm.is_empty() {
        return true;
    }
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.len() > 14 {
        return false;
    }
    // Allow "can you hear me" / "how are you" even though they have "how" — handle explicitly first!
    const EXACT_SMALL_TALK: &[&str] = &[
        "hey can you hear me",
        "hi can you hear me",
        "hello can you hear me",
        "can you hear me",
        "testing can you hear me",
        "thanks thats all",
        "thanks that s all",
        "thank you thats all",
        "thank you that s all",
        "okay thanks",
        "ok thanks",
        "thanks",
        "thank you",
        "thanks bye",
        "bye",
        "goodbye",
        "see you",
        "talk later",
        "sounds good",
        "got it thanks",
        "got it",
        "hey",
        "hi",
        "hello",
        "good morning",
        "good evening",
        "good night",
        "how are you",
        "how are you doing",
        "hm you know i like how this is going",
        "i like how this is going",
    ];
    if EXACT_SMALL_TALK.contains(&norm.as_str()) {
        return true;
    }
    if words.iter().any(|w| WORK_CUES.contains(w)) {
        return false;
    }
    const SMALL_WORDS: &[&str] = &[
        "hey", "hi", "hello", "thanks", "thank", "you", "ok", "okay", "great", "awesome", "cool",
        "nice", "good", "all", "done", "bye", "goodbye", "hear", "me", "can", "that", "thats", "s",
        "is", "it", "for", "now", "alright", "sure", "yes", "yeah", "yep", "no", "nope", "got",
        "sounds", "like", "this", "going", "hm", "hmm", "well", "know", "i",
    ];
    words.iter().all(|w| SMALL_WORDS.contains(w))
}

/// True when the owner is unconditionally retracting or changing an earlier open question (Contract §0f).
/// `"instead of"` is NOT unconditional here: [`instead_of_about`] checks whether it actually names
/// the open question so an unrelated `"instead of"` never drops a lead's answer.
pub(crate) fn is_question_change_or_drop(utterance: &str) -> bool {
    let padded = format!(" {} ", crate::voice_call::normalize_sentence(utterance));
    const CUES: &[&str] = &[
        " never mind ",
        " nevermind ",
        " forget it ",
        " forget that ",
        " scratch that ",
        " drop that ",
        " drop it ",
        " cancel that ",
        " changed my mind ",
        " change that ",
        " change my question ",
        " skip that ",
        " no wait ",
        " i meant ",
    ];
    // Inside an order to somebody ("tell Monty to cancel that deploy") a cue is what he orders, unless it opens a clause.
    let order = hand_on(utterance, &[]) == HandOn::Order;
    let opens = |clause: &str| {
        let clause = crate::voice_call::normalize_sentence(clause);
        let words: Vec<&str> = clause.split_whitespace().collect();
        let led = [&words[..], &words[lead_in(&words).0..]].map(|w| format!(" {} ", w.join(" ")));
        CUES.iter().any(|c| led.iter().any(|l| l.starts_with(c)))
    };
    // "What is actually open?" changes no question; "actually, ask them about the harbor one" does.
    CUES.iter().any(|c| padded.contains(c)) && (!order || utterance.split(['.', ',', ';', '!', '?', '\u{2014}', '\n']).any(opens))
        || (padded.contains(" actually ") || (padded.contains(" instead ") && !padded.contains(" instead of ")))
            && hand_on(utterance, &[]) != HandOn::No
}

/// True when `utterance` contains the phrase `"instead of"`.
pub(crate) fn has_instead_of(utterance: &str) -> bool {
    format!(" {} ", crate::voice_call::normalize_sentence(utterance)).contains(" instead of ")
}

/// True when `"instead of ..."` in `utterance` actually refers to an open item (`item_about`, `item_what`),
/// either by naming a distinguishing topic word from that item or via a clause-leading anaphoric reference
/// (`"instead of that"`, `"instead of that question"`, `"instead of asking"`).
pub(crate) fn instead_of_about(utterance: &str, item_about: &str, item_what: &str) -> bool {
    // What he names stands in the same sentence, before its next comma or side clause.
    let said = utterance.split(['.', '?', '!']).map(str::to_lowercase).find(|s| has_instead_of(s)).unwrap_or_default();
    let Some((before, after)) = said.split_once("instead of ") else {
        return false;
    };
    let before = crate::voice_call::normalize_sentence(before);
    let after = crate::voice_call::normalize_sentence(after.split([',', ';', ':']).next().unwrap_or(""));
    const SIDE: &[&str] = &["for", "in", "on", "when", "because", "and", "so", "if", "while", "but", "then"];
    let after_words: Vec<&str> = after.split_whitespace().take(6).take_while(|w| !SIDE.contains(w)).collect();
    if after_words.is_empty() {
        return false;
    }
    let before_words: Vec<&str> = before.split_whitespace().collect();
    let clause_start = before_words.len() <= 2
        && before_words.iter().all(|w| matches!(*w, "actually" | "no" | "well" | "so" | "okay" | "ok" | "wait" | "and" | "but"));
    // "Fix it now instead of waiting for the review" is about the fix, not about what he asked.
    let asking = after_words.first() == Some(&"asking") && after_words[1..].iter().any(|w| matches!(*w, "him" | "her" | "them" | "that" | "lead"));
    if asking
        || (clause_start && matches!(after_words.first(), Some(&("asking" | "waiting" | "checking"))))
        || after_words.starts_with(&["that", "question"])
        || (clause_start && matches!(after_words.first(), Some(&("that" | "it" | "this"))))
    {
        return true;
    }
    const STOP: &[&str] = &[
        "that", "this", "these", "those", "with", "from", "about", "what", "when", "where", "which",
        "some", "more", "just", "have", "been", "will", "would", "could", "should", "they", "them",
        "their", "there", "then", "than", "into", "onto", "over", "also", "only", "very", "make",
        "made", "using", "used", "time", "timing", "lead", "asked", "seat", "check", "open",
        "passed", "fallback", "tell", "claude", "fleet",
    ];
    let item_norm = crate::voice_call::normalize_sentence(&format!("{item_about} {item_what}"));
    let item_tokens: Vec<&str> = item_norm
        .split_whitespace()
        .filter(|w| w.len() >= 4 && !STOP.contains(w))
        .collect();
    if item_tokens.is_empty() {
        return false;
    }
    after_words
        .iter()
        .filter(|w| w.len() >= 4 && !STOP.contains(w))
        .any(|aw| {
            item_tokens.iter().any(|iw| {
                *aw == *iw
                    || (aw.len().min(iw.len()) >= 5 && (aw.starts_with(*iw) || iw.starts_with(*aw)))
            })
        })
}

/// Whose word a row is (Contract §0f). The model never decides it: a row goes out as his only when his own words of THIS
/// turn hold an order to hand on, an imperative with a receiver ([`hand_on`]). Everything else goes out as the voice's own
/// question that quotes him: a smaller claim, and nothing is lost. `Drop` sends nothing: small talk, "hold on", an order
/// he forbids ("don't tell the lead yet"), a question he drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassPolicy {
    OwnerPass,
    FrontQuestion,
    Drop,
}

/// `receivers`: the names of agents and projects, for "have X do"; the other forms need none.
pub(crate) fn classify_pass_policy(utterance: &str, receivers: &[String]) -> PassPolicy {
    if is_pure_small_talk(utterance) || is_hold_phrase(utterance) || takes_it_back(utterance) {
        return PassPolicy::Drop;
    }
    match hand_on(utterance, receivers) {
        HandOn::Order => return PassPolicy::OwnerPass,
        HandOn::Forbidden => return PassPolicy::Drop,
        HandOn::Question | HandOn::No => {}
    }
    const DROP_CUES: &[&str] = &[
        " never mind ",
        " nevermind ",
        " forget it ",
        " forget that ",
        " scratch that ",
        " drop that ",
        " drop it ",
        " leave it ",
        " cancel that ",
        " good boy ",
    ];
    let padded = format!(" {} ", crate::voice_call::normalize_sentence(utterance));
    if DROP_CUES.iter().any(|c| padded.contains(c)) {
        return PassPolicy::Drop;
    }
    PassPolicy::FrontQuestion
}

/// "Tell the lead to stop the tests. No, wait, never mind.": the last thing he says takes back what stood before it.
pub(crate) fn takes_it_back(utterance: &str) -> bool {
    let text = crate::voice_call::normalize_sentence(
        utterance
            .split(['.', ',', ';', '!', '?', '\u{2014}', '\n'])
            .rfind(|c| c.chars().any(char::is_alphanumeric) && !matches!(c.trim().to_ascii_lowercase().as_str(), "please" | "thanks" | "thank you"))
            .unwrap_or(""),
    );
    let words: Vec<&str> = text.split_whitespace().filter(|w| *w != "wait").collect();
    let last = words[lead_in(&words).0..].join(" ");
    let last = [" please", " for now", " then"].iter().find_map(|tail| last.strip_suffix(tail)).unwrap_or(&last);
    matches!(last, "never mind" | "nevermind" | "never mind that" | "forget it" | "forget that" | "scratch that" | "cancel that" | "dont send it" | "dont send that")
}

/// What his words of one turn say about handing something on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandOn {
    /// "tell X ...", "ask X to ...", "let X know ...", "pass that on to X", "have X do ...".
    Order,
    /// "ask X when ...": he wants a question asked.
    Question,
    /// "don't tell X".
    Forbidden,
    No,
}

/// Words that stand where a receiver would, and are none: "tell me", "tell if", "let us", "ask about".
const NO_RECEIVER: &[&str] = &[
    "me", "us", "you", "myself", "yourself", "ourselves", "if", "whether", "how", "what", "when", "why", "which", "where",
    "who", "whos", "from", "by", "about", "a", "an", "that", "this",
];
const PRONOUNS: &[&str] = &["him", "her", "them", "he", "she", "they"];
const ASKING_WORDS: &[&str] = &["if", "whether", "how", "what", "whats", "when", "why", "which", "where", "who", "whos", "whose"];

pub(crate) fn hand_on(utterance: &str, receivers: &[String]) -> HandOn { hand_on_by(utterance, receivers, true) }

/// He hands something to "him" and names nobody beside it: whom he means stands in what was said before. "Them all" is everybody.
pub(crate) fn hands_to_him(utterance: &str, receivers: &[String]) -> bool {
    let hands = |pronouns| matches!(hand_on_by(utterance, receivers, pronouns), HandOn::Order | HandOn::Question);
    hands(true) && !hands(false)
}

/// `pronouns`: whether "him" is a receiver too.
fn hand_on_by(utterance: &str, receivers: &[String], pronouns: bool) -> HandOn {
    let text: String = utterance.chars().filter(|c| !matches!(c, '\'' | '\u{2019}')).flat_map(char::to_lowercase).collect();
    let mut found = HandOn::No;
    for sentence in text.split_inclusive(['.', '?', '!', '\n']) {
        let ends_asking = sentence.trim_end().ends_with('?');
        let mut told_by_another = false;
        for clause in sentence.split([',', ';', ':', '"', '\u{201c}', '\u{201d}', '\u{2014}']) {
            let words: Vec<&str> = clause.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
            if words.is_empty() {
                continue;
            }
            match hand_on_clause(&words, ends_asking, receivers, pronouns) {
                HandOn::Order if !told_by_another => return HandOn::Order,
                HandOn::Question if !told_by_another && found == HandOn::No => found = HandOn::Question,
                HandOn::Forbidden => found = HandOn::Forbidden,
                _ => {}
            }
            // "He said, tell the lead to stop": the words after it are another's.
            const REPORTS: &[&str] = &["said", "says", "say", "told", "tells", "asked", "wrote", "writes", "goes"];
            told_by_another = words.iter().rev().take(2).any(|w| REPORTS.contains(w));
        }
    }
    found
}

fn hand_on_clause(words: &[&str], ends_asking: bool, receivers: &[String], pronouns: bool) -> HandOn {
    let (start, polite) = lead_in(words);
    let mut found = HandOn::No;
    for (i, verb) in words.iter().enumerate() {
        let handed = handed_on(verb, &words[i + 1..], receivers, pronouns);
        if handed == HandOn::No {
            continue;
        }
        let near = |back: usize| i.checked_sub(back).map_or("", |at| words[at]);
        let negated = |back: usize| matches!(near(back), "dont" | "never") || (near(back) == "not" && near(back + 1) == "do");
        if negated(1) || (matches!(near(1), "please" | "ever" | "even" | "just") && negated(2)) {
            found = HandOn::Forbidden;
            continue;
        }
        let before = &words[start.min(i)..i];
        let holds = |stop: &[&str]| before.iter().any(|w| stop.contains(w));
        let not_his = holds(&["dont", "not", "never", "didnt", "cant", "cannot", "couldnt", "wont", "wouldnt", "shouldnt"])
            || before.windows(2).any(|w| matches!(w, ["should", "i" | "we"] | ["did" | "have" | "do", "you" | "he" | "she" | "we" | "they"] | ["i" | "you" | "he" | "she" | "they", "told" | "said" | "asked"]));
        let imperative = before.is_empty()
            || !not_his
                && match near(1) {
                    "so" => true,
                    // "He should fix it and tell the lead": the second verb has the first one's subject.
                    "and" | "then" | "also" | "just" | "please" | "now" => !holds(&[
                        "i", "you", "he", "she", "we", "they", "should", "will", "would", "could", "can", "might", "must", "did", "does", "do", "to",
                    ]),
                    _ => false,
                };
        // "Tell him to stop?" asks; "can you tell him to stop?" orders.
        if imperative && (polite || !ends_asking) {
            if handed == HandOn::Order {
                return HandOn::Order;
            }
            found = handed;
        }
    }
    found
}

/// How many words before the clause's own start only lead in to it, and whether they ask politely ("can you ...").
fn lead_in(words: &[&str]) -> (usize, bool) {
    const PHRASES: &[(&[&str], bool)] = &[
        (&["i", "want", "you", "to"], true),
        (&["i", "need", "you", "to"], true),
        (&["i", "would", "like", "you", "to"], true),
        (&["id", "like", "you", "to"], true),
        (&["go", "ahead", "and"], false),
        (&["maybe", "you", "can"], true),
        (&["maybe", "you", "could"], true),
        (&["maybe", "you", "should"], true),
        (&["can", "you"], true),
        (&["could", "you"], true),
        (&["would", "you"], true),
        (&["will", "you"], true),
    ];
    const SINGLE: &[&str] = &[
        "please", "then", "and", "so", "okay", "ok", "now", "also", "just", "yes", "yeah", "yep", "no", "well", "hey", "hi",
        "alright", "right", "actually", "oh", "uh", "um", "first", "next", "lastly", "great", "good", "thanks", "cool", "sure",
        "perfect", "hmm", "maybe", "perhaps",
    ];
    let (mut at, mut polite) = (0, false);
    loop {
        if let Some((phrase, asks)) = PHRASES.iter().find(|(phrase, _)| words[at..].starts_with(phrase)) {
            at += phrase.len();
            polite |= asks;
        } else if words.get(at).is_some_and(|w| SINGLE.contains(w)) {
            at += 1;
        } else {
            return (at, polite);
        }
    }
}

/// Whether `verb` with the words after it hands something to a named receiver.
fn handed_on(verb: &str, rest: &[&str], receivers: &[String], pronouns: bool) -> HandOn {
    let Some(first) = rest.first() else { return HandOn::No };
    let is_one = |who: &str| !NO_RECEIVER.contains(&who) && (pronouns || !PRONOUNS.contains(&who));
    let named = is_one(first) || rest.starts_with(&["them", "all"]);
    let soon = |word: &str, within: usize| rest.iter().take(within).skip(1).position(|w| *w == word).map(|at| at + 1);
    match verb {
        "tell" if named => HandOn::Order,
        "ask" if named => match soon("to", 9) {
            Some(to) if !rest[..to].iter().any(|w| ASKING_WORDS.contains(w)) => HandOn::Order,
            _ => HandOn::Question,
        },
        "let" if named && soon("know", 7).is_some() => HandOn::Order,
        "pass" | "relay" | "forward" | "send" => {
            let on = matches!(*first, "on" | "along") || matches!(*first, "it" | "this" | "that" | "these" | "those" | "them");
            let to = soon("to", 9).and_then(|to| rest.get(to + 1));
            if on && to.is_some_and(|who| is_one(who)) { HandOn::Order } else { HandOn::No }
        }
        "have" => {
            let Some(does) = named_receiver(rest, receivers).and_then(|n| rest.get(n)) else { return HandOn::No };
            // "have meadow and orchard landed anything", "have the lead's notes been read": a question about what was done.
            const NO_ORDER: &[&str] = &[
                "and", "or", "been", "had", "got", "gotten", "done", "gone", "made", "sent", "seen", "built", "left", "said", "given",
                "taken", "written", "shown", "found", "come", "become", "begun", "broken", "any", "anything", "a", "an", "the", "to",
                "on", "in", "at", "already", "ever", "yet", "not",
            ];
            let past = does.ends_with("ed") && !does.ends_with("eed") && !matches!(*does, "embed" | "shed");
            if past || NO_ORDER.contains(does) { HandOn::No } else { HandOn::Order }
        }
        _ => HandOn::No,
    }
}

/// Whom "ask X" names in his words, as he said it: "home lab claude", "the lead". A bare "him" is nobody here.
pub(crate) fn asked_whom(utterance: &str, receivers: &[String]) -> Option<String> {
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    words.iter().enumerate().filter(|(_, w)| **w == "ask").find_map(|(at, _)| {
        let rest = &words[at + 1..];
        named_receiver(rest, receivers).map(|n| rest[..n].join(" "))
    })
}

/// Whom his sentence speaks of, wherever the name stands in it: "is the harbor agent still working".
pub(crate) fn named_in(utterance: &str, receivers: &[String]) -> Option<String> {
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    (0..words.len()).find_map(|at| {
        let rest = &words[at..];
        let article = usize::from(matches!(rest.first(), Some(&("the" | "my" | "our"))));
        named_receiver(rest, receivers).map(|n| rest[article..n].join(" "))
    })
}

/// "Check with the lead", "find out from worker one": an order to ask somebody that [`hand_on`] does not count as one.
pub(crate) fn wants_somebody_asked(utterance: &str, receivers: &[String]) -> bool {
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    [["check", "with"], ["out", "from"], ["hear", "from"]].iter().any(|verb| {
        words.windows(2).enumerate().any(|(at, two)| two == verb.as_slice() && named_receiver(&words[at + 2..], receivers).is_some())
    })
}

/// Words that hand something on or point at it, and name no subject of their own.
const NO_SUBJECT: &[&str] = &[
    "the", "and", "you", "your", "youre", "can", "could", "will", "would", "should", "please", "maybe", "perhaps", "just", "also", "okay", "yes",
    "yeah", "yep", "sure", "well", "now", "then", "thanks", "thank", "good", "glad", "great", "right", "appropriate", "proper", "correct", "same",
    "both", "them", "that", "thats", "this", "those", "these", "him", "her", "his", "she", "they", "one", "ones", "about", "ask", "asking",
    "asked", "tell", "telling", "pass", "passing", "passed", "send", "sending", "sent", "forward", "triage", "report", "reported", "look",
    "looking", "check", "find", "figure", "out", "get", "give", "have", "has", "had", "was", "were", "are", "did", "does", "want", "wanted", "need",
    "like", "make", "making", "know", "understand", "issue", "issues", "problem", "problems", "bug", "bugs", "thing", "things", "fault", "faults",
    "question", "somebody", "someone", "person", "people", "team", "agent", "agents", "expert", "experts", "lead", "seat", "claude", "direct",
    "directly", "through", "with", "from", "for", "into", "exact", "exactly", "word", "words", "worker", "detail", "details", "whole", "full", "again",
    "instead", "really", "actually", "mean", "meant", "said", "say", "fix", "handle", "take", "care", "what", "who", "how", "why", "when", "not",
    "dont", "let", "lets", "here", "there", "all", "any",
];

/// Whether his words only point back ("yes, that", "ask him about it"): then what he said before is what he means.
pub(crate) fn points_back(utterance: &str, receivers: &[String]) -> bool {
    let norm = crate::voice_call::normalize_sentence(utterance);
    // Whom he names is no subject.
    let norm = asked_whom(utterance, receivers).map_or_else(|| norm.clone(), |whom| norm.replacen(&whom, "", 1));
    let words: Vec<&str> = norm.split_whitespace().collect();
    let own = words.iter().filter(|w| w.len() > 2 && !NO_SUBJECT.contains(w)).count();
    own == 0 || (own == 1 && words.iter().any(|w| matches!(*w, "it" | "that" | "this" | "them" | "those" | "these" | "both" | "yes" | "yeah" | "yep")))
}

/// "That should be X", "not Y, X", "relay that to X": whom he names to get what he said before.
pub(crate) fn redirects_to(utterance: &str, receivers: &[String]) -> Option<String> {
    const CUES: &[&[&str]] = &[&["should", "be"], &["should", "go", "to"], &["should", "gone", "to"], &["should", "been"], &["meant", "for"], &["supposed", "to", "go", "to"]];
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().filter(|w| !matches!(*w, "really" | "actually" | "probably" | "have")).collect();
    let start = lead_in(&words).0;
    // Where a name may stand. "not Y, X": the one after Y, else Y is who should not have it.
    let after_not = (words.get(start) == Some(&"not")).then(|| named_receiver(&words[start + 1..], receivers)).flatten().map(|n| start + 1 + n);
    let after_cue = (0..words.len()).filter_map(|at| {
        let rest = &words[at..];
        let handed = matches!(rest, ["relay" | "pass" | "forward" | "send", "that" | "it" | "this", ..]);
        let to = handed.then(|| 2 + usize::from(matches!(rest.get(2), Some(&("on" | "along"))))).filter(|to| rest.get(*to) == Some(&"to"));
        CUES.iter().find(|cue| rest.starts_with(cue)).map(|cue| cue.len()).or_else(|| to.map(|to| to + 1)).map(|len| at + len)
    });
    after_cue.chain(after_not).find_map(|at| named_receiver(&words[at..], receivers).map(|n| words[at..at + n].join(" ")))
}

/// Whether he wants what he just told handed to somebody: "triage that", "are you passing them on?".
/// Plain status questions ("what did the expert say about that?", "did anyone fix that?") are NOT hand-on requests.
pub(crate) fn wants_it_handed_on(utterance: &str) -> bool {
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let (start, polite) = lead_in(&words);
    let first = words.get(start).copied().unwrap_or("");
    let second = words.get(start + 1).copied().unwrap_or("");
    let hand_verb = |w: &str| {
        matches!(
            w,
            "triage" | "triaging" | "pass" | "passing" | "forward" | "forwarding" | "send" | "sending" | "report" | "reporting"
        )
    };
    let status_q = matches!(
        first,
        "what" | "who" | "when" | "why" | "how" | "where" | "which" | "is" | "was" | "were" | "has" | "have" | "does" | "do"
    ) || (matches!(first, "are" | "did") && !(second == "you" && words[start + 2..].iter().any(|w| hand_verb(w))));
    if !polite && status_q {
        return false;
    }
    words.iter().any(|w| hand_verb(w) || matches!(*w, "expert" | "experts" | "fix" | "handle"))
}

/// Whether he tells of something that is broken or odd. A question about one is none: that is looked up.
pub(crate) fn tells_a_fault(utterance: &str) -> bool {
    const PLAIN: &[&str] = &[
        " bug ", " glitch ", " broken ", " crashes ", " crashed ", " keeps crashing ", " doesnt work ", " does not work ", " isnt working ", " not working ",
        " stopped working ", " doesnt open ", " wont open ", " doesnt load ", " wont load ", " too quiet ", " too loud ", " very quiet ", " very low ", " too low ", " took me out of ", " cuts off ", " error message ",
    ];
    const ODD: &[&str] = &[" strange ", " weird ", " odd ", " wrong ", " annoying ", " seems off ", " is off "];
    const HAPPENS: &[&str] = &[
        " every time ", " each time ", " sometimes ", " keeps ", " always ", " when i ", " when it ", " when you ", " when your ", " when the ", " again ", " first ",
    ];
    const OVER: &[&str] = &[" is fixed ", " was fixed ", " got fixed ", " no longer ", " no bug ", " works now ", " working now "];
    const INDIRECT_Q: &[&str] = &[
        " i wonder ", " wondering ", " let me know if ", " let me know whether ", " see if ", " see whether ",
        " find out if ", " find out whether ", " check if ", " check whether ", " quick question ", " do you know ", " any idea ",
    ];
    if utterance.contains('?') {
        return false;
    }
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let start = lead_in(&words).0;
    let first = words.get(start).copied().unwrap_or("");
    let second = words.get(start + 1).copied().unwrap_or("");
    let when_q = first == "when"
        && matches!(
            second,
            "did" | "does" | "do" | "was" | "were" | "is" | "are" | "has" | "have" | "will" | "would" | "can" | "could" | "should"
        );
    let asks = matches!(
        first,
        "tell" | "did" | "does" | "do" | "is" | "are" | "was" | "were" | "has" | "have" | "will" | "would" | "can" | "could" | "should" | "may" | "might"
        | "any" | "give" | "show" | "explain" | "check" | "look"
    ) || when_q
        || (first != "when" && ASKING_WORDS.contains(&first));
    let padded = format!(" {norm} ");
    let holds = |any: &[&str]| any.iter().any(|w| padded.contains(w));
    !asks && !holds(INDIRECT_Q) && !holds(OVER) && (holds(PLAIN) || (holds(ODD) && holds(HAPPENS)))
}

/// Whether what the model wrote for an agent is about something he named: at least half of its own words are in his turns.
/// It once passed on a subject of its own instructions' example in the place of his.
pub(crate) fn is_his_subject(summary: &str, his: &[&str]) -> bool {
    let subject = |text: &str| -> Vec<String> {
        let norm = crate::voice_call::normalize_sentence(text);
        let words = norm.split_whitespace().filter(|w| w.chars().count() > 3 && !NO_SUBJECT.contains(w));
        // "crashes" and "crashed" are one word here.
        words.map(|w| w.chars().take(5).collect()).collect()
    };
    let (asked, said) = (subject(summary), his.iter().flat_map(|t| subject(t)).collect::<Vec<_>>());
    asked.iter().filter(|w| said.contains(*w)).count() * 2 >= asked.len()
}

/// How many words at the start of `rest` name an agent, a project or a lead.
fn named_receiver(rest: &[&str], receivers: &[String]) -> Option<usize> {
    let article = usize::from(matches!(rest.first(), Some(&("the" | "my" | "our"))));
    let known = |words: &[&str]| {
        let said = words.concat();
        said.len() >= 3
            && receivers.iter().any(|r| {
                compact_alnum(r) == said
                    // "next" ends a successor seat's name and stands in "next week": alone it names nobody.
                || (words.len() == 1 && said.len() >= 4 && said != "next" && distinguishing_tokens(r).contains(&said))
                    || (words.len() >= 2 && {
                        let toks = distinguishing_tokens(r);
                        !toks.is_empty() && words.iter().all(|w| toks.iter().any(|t| t == w))
                    })
            })
    };
    (article + 1..=rest.len().min(article + 5)).rev().find(|&n| {
        let name = &rest[article..n];
        match name.split_last() {
            Some((&"lead", before)) => before.is_empty() || known(before),
            _ => known(name),
        }
    })
}

/// True when the owner asked the voice to pause ("hold on", "one second", "hang on") so returning
/// answers wait until he speaks again (Contract §0e).
pub(crate) fn is_hold_phrase(utterance: &str) -> bool {
    let norm = crate::voice_call::normalize_sentence(utterance);
    const HOLDS: &[&str] = &[
        "hold on",
        "hold on a second",
        "hold on one second",
        "hold on a sec",
        "one second",
        "one sec",
        "just a second",
        "just a sec",
        "hang on",
        "hang on a second",
        "wait a second",
        "wait a sec",
        "give me a second",
        "give me a sec",
        "give me a moment",
        "one moment",
    ];
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = words[lead_in(&words).0..].join(" ");
    // "Hold on, let me cross the street" is one too; "hold on that release" and "hold on, what was that?" are not.
    HOLDS.iter().any(|hold| {
        said.strip_prefix(hold).is_some_and(|rest| {
            rest.is_empty() || [" please", " let me ", " im ", " i have to ", " i need to ", " i gotta "].iter().any(|go| rest.starts_with(go))
        })
    })
}

/// "Go on", "more, please": the rest of what he was just told, and nothing beside it.
pub(crate) fn wants_the_rest(utterance: &str) -> bool {
    const REST: &[&str] = &[
        "go on", "keep going", "continue", "more", "say more", "tell me more", "the rest", "tell me the rest", "give me the rest",
        "read the rest", "read on",
    ];
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = words[lead_in(&words).0..].join(" ");
    REST.contains(&said.strip_suffix(" please").unwrap_or(&said))
}

/// He asks for all of it ("tell me everything", a recap, "in detail"), so nothing of the answer is held back.
fn wants_it_all(utterance: &str) -> bool {
    const ALL: &[&str] = &[
        " recap ", " catch me up ", " tell me everything ", " everything you know ", " everything you have ", " tell me more ", " in detail ",
        " in full ", " the details ", " all of it ", " the whole story ", " the whole thing ", " the whole list ", " full answer ", " full story ", " full report ", " walk me through ",
        " word for word ", " long version ",
    ];
    const SHORT: &[&str] = &[" dont ", " not ", " no recap ", " without ", " short ", " brief ", " briefly "];
    let norm = format!(" {} ", crate::voice_call::normalize_sentence(utterance));
    wants_the_rest(utterance) || (ALL.iter().any(|a| norm.contains(a)) && !SHORT.iter().any(|s| norm.contains(s)))
}

/// How much of one answer is read to him. The model is asked for three sentences and does not hold it, so every
/// answer passes here: what he is told at once, what comes back from a look-up, what an agent replied.
pub(crate) struct SpokenCap {
    all: bool,
    /// A tone's own limit, which no sentence after the first goes over.
    most: Option<usize>,
    sentences: usize,
    words: usize,
    withheld: Vec<String>,
}

impl SpokenCap {
    /// The cap for the answer to `asked`; `most` is the limit of the tone, if it has one.
    pub(crate) fn new(asked: &str, most: Option<usize>) -> Self {
        Self { all: wants_it_all(asked), most, sentences: 0, words: 0, withheld: Vec::new() }
    }

    /// Whether the next sentence of the answer is spoken; one that is not, or that would go over the limit, is withheld.
    pub(crate) fn admits(&mut self, sentence: &str) -> bool {
        let count = sentence.split_whitespace().count();
        if !self.all && (!self.withheld.is_empty() || self.sentences >= MAX_SPOKEN_SENTENCES || !self.fits(count, self.most.unwrap_or(MAX_SPOKEN_WORDS))) {
            self.withheld.push(sentence.to_owned());
            return false;
        }
        self.sentences += 1;
        self.words += count;
        true
    }

    fn fits(&self, count: usize, most: usize) -> bool {
        self.sentences == 0 || self.words + count <= most
    }

    /// The answer is over: the short question to him it ended with, which is spoken after all, and the rest that is not.
    pub(crate) fn close(mut self) -> (Option<String>, String) {
        let short = |count: usize| count <= MAX_CLOSING_QUESTION_WORDS && self.most.is_none_or(|most| self.fits(count, most));
        let asks = self.withheld.last().is_some_and(|s| s.ends_with('?') && short(s.split_whitespace().count()));
        let question = if asks { self.withheld.pop() } else { None };
        (question, self.withheld.join(" "))
    }

    /// A whole answer that came back: what is read to him, and the rest.
    pub(crate) fn cut(asked: &str, text: &str, most: Option<usize>) -> (String, String) {
        let mut cap = Self::new(asked, most);
        let mut said: Vec<String> = crate::voice_call::split_sentences_for_dedup(text).into_iter().filter(|s| cap.admits(s)).collect();
        if cap.withheld.is_empty() {
            return (text.to_owned(), String::new());
        }
        let (question, rest) = cap.close();
        if !rest.is_empty() {
            said.push(MORE_LINE.to_owned());
        }
        said.extend(question);
        (said.join(" "), rest)
    }
}

/// A lead's answer to a report he asked for, up to this long, is read whole.
const MOST_REPORT_SENTENCES: usize = 5;
const MOST_REPORT_WORDS: usize = 110;

/// `(read, rest)` of such an answer. What is held back of a longer one are its figures, never the things he asked for.
pub(crate) fn cut_report(text: &str) -> (String, String) {
    let all = crate::voice_call::split_sentences_for_dedup(text);
    let words = |s: &str| s.split_whitespace().count();
    let figures = |s: &str| {
        let n = s.split_whitespace().filter(|w| w.chars().any(|c| c.is_ascii_digit())).count();
        n >= 2 && n * 6 >= words(s)
    };
    let mut kept = vec![true; all.len()];
    let over = |kept: &[bool]| {
        let (n, total) = all.iter().zip(kept).filter(|(_, k)| **k).fold((0, 0), |(n, total), (s, _)| (n + 1, total + words(s)));
        n > 1 && (n > MOST_REPORT_SENTENCES || total > MOST_REPORT_WORDS)
    };
    // The figures go first, from the last; only then whatever stands last.
    for only_figures in [true, false] {
        for at in (0..all.len()).rev() {
            if over(&kept) && (!only_figures || figures(&all[at])) {
                kept[at] = false;
            }
        }
    }
    let pick = |want: bool| all.iter().zip(&kept).filter(|(_, k)| **k == want).map(|(s, _)| s.as_str()).collect::<Vec<_>>().join(" ");
    let (mut read, rest) = (pick(true), pick(false));
    if !rest.is_empty() {
        read = format!("{read} {MORE_LINE}");
    }
    (read, rest)
}

/// Of the sentences [`claims_agent_asked`] finds: one that says what was done before, not what is done now.
pub(crate) fn claims_asked_before(sentence: &str) -> bool {
    let lower = sentence.to_lowercase().replace('\u{2019}', "'");
    ["i asked ", "i've asked ", "i have asked ", "i sent ", "i've sent ", "i passed ", "i've passed ", "i told ", "i've told ", "i let "].iter().any(|p| lower.contains(p))
}

/// True when a spoken sentence claims we asked/passed to an agent (Contract §0e #2: hold back
/// until the room row actually exists!).
pub(crate) fn claims_agent_asked(sentence: &str) -> bool {
    let mut lower = sentence.to_ascii_lowercase().replace('\u{2019}', "'");
    for his in ["you were asking ", "you're asking ", "you are asking ", "you asking "] {
        lower = lower.replace(his, "");
    }
    // "I'll tell the lead" is one too; "I'll tell you" and "I'll let you know" are not.
    const TELLS: &[&str] = &[
        "i'll tell ", "i will tell ", "i'm telling ", "telling the ", "i told ", "i've told ", "i'll let ", "i will let ", "i've let ", "i let ",
        "i'll pass ", "i will pass ", "i'll forward ", "i'll send ", "passing it ", "passing this ",
    ];
    if TELLS.iter().any(|p| lower.match_indices(p).any(|(at, _)| !lower[at + p.len()..].starts_with("you"))) {
        return true;
    }
    const PATTERNS: &[&str] = &[
        "i asked ",
        "i've asked ",
        "i have asked ",
        "asking the ",
        "asking ",
        "i'm asking ",
        "i am asking ",
        "i'll ask ",
        "i will ask ",
        "let me ask ",
        "i sent ",
        "sent that to ",
        "sent to ",
        "sending that to ",
        "passing that to ",
        "i passed ",
        "passed that to ",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// A sentence of hers that promises to come back to him later. She can not: it stands only when an agent has a row that will.
pub(crate) fn promises_later(sentence: &str) -> bool {
    let lower = sentence.to_ascii_lowercase().replace('\u{2019}', "'");
    const PROMISES: &[&str] = &["remind you", "let you know", "keep an eye", "tell you when", "keep you posted", "keep track", "keep that in mind", "keep it in mind"];
    ["i'll ", "i will ", "i can "].iter().any(|i| lower.match_indices(i).any(|(at, _)| PROMISES.iter().any(|p| lower[at + i.len()..].starts_with(p))))
}

/// "Remind me to ...", "let me know when ...", "keep an eye on ...": he wants to be told later. `Some(true)`: reminded.
/// Not one that asks for something known: "remind me what ...", "tell me when it was".
pub(crate) fn wants_telling(utterance: &str) -> Option<bool> {
    const BEFORE: &[&str] = &["can you ", "could you ", "will you ", "would you ", "and ", "also "];
    const ASKS: &[&str] = &["what", "who", "where", "which", "how", "why", "whether", "if"];
    let known = |when: &str| {
        let words: Vec<&str> = when.split(' ').collect();
        matches!(words.first(), Some(&("is" | "are" | "will" | "does" | "do" | "can")))
            || matches!(words.last(), Some(&("is" | "are")))
            || words.iter().any(|w| matches!(*w, "was" | "were" | "did" | "had"))
    };
    if takes_it_back(utterance) {
        return None;
    }
    let clauses: Vec<String> = utterance.split(['.', ',', ';', '!', '?', '\u{2014}', '\n']).map(crate::voice_call::normalize_sentence).filter(|c| !c.is_empty()).collect();
    clauses.iter().enumerate().find_map(|(at, norm)| {
        let words: Vec<&str> = norm.split_whitespace().collect();
        let mut said = words[lead_in(&words).0..].join(" ");
        while let Some(rest) = BEFORE
            .iter()
            .find_map(|head| said.strip_prefix(head))
            .or_else(|| said.split_once(' ').filter(|(first, _)| POLITE.contains(first)).map(|(_, rest)| rest))
        {
            said = rest.to_owned();
        }
        // Hearing puts a mark where he only paused: "Could you remind me? To water the plants."
        if said == "remind me" {
            return clauses.get(at + 1).is_some_and(|next| next.starts_with("to ")).then_some(true);
        }
        if let Some(what) = said.strip_prefix("remind me ") {
            let what = what.strip_prefix("again ").unwrap_or(what);
            let what = what.strip_prefix("of ").unwrap_or(what);
            let asks = what.split(' ').next().is_some_and(|w| ASKS.contains(&w)) || what.strip_prefix("when ").is_some_and(known);
            return (!asks).then_some(true);
        }
        // "Tell me if ..." asks about now.
        const LATER: &[&str] = &["let me know when ", "let me know if ", "let me know once ", "let me know as soon as ", "tell me once ", "tell me as soon as "];
        if let Some(when) = LATER.iter().find_map(|head| said.strip_prefix(head)) {
            return (!known(when)).then_some(false);
        }
        // "Tell me when the train leaves" asks for a time; only what work of ours finishes or reports is waited for.
        const DONE: &[&str] = &[
            "done", "finished", "finishes", "ready", "complete", "completes", "completed", "lands", "landed", "passes", "passed", "fails", "failed",
            "ships", "shipped", "merged", "deployed", "released", "answers", "answered", "replies", "replied", "reports", "back", "green",
        ];
        if let Some(when) = said.strip_prefix("tell me when ") {
            return (!known(when) && when.split(' ').any(|w| DONE.contains(&w))).then_some(false);
        }
        let watched = said.strip_prefix("keep an eye on ").is_some()
            || said.strip_prefix("watch ").is_some_and(|rest| format!(" {rest} ").find(" for me ").is_some_and(|at| at > 0));
        watched.then_some(false)
    })
}

/// Strip leading articles and trailing space-separated role words (`"the gpu AI lead"` -> `"gpu AI"`)
/// without altering hyphenated seat names like `"fleet-democc-expert"`.
pub(crate) fn strip_spoken_seat_qualifiers(raw: &str) -> String {
    let mut s = raw.trim().trim_start_matches('@').trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let mut changed = false;
        for head in ["the ", "our ", "my "] {
            if lower.starts_with(head) && s.len() > head.len() {
                s = s[head.len()..].trim();
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }
        for tail in [" lead", " seat", " agent"] {
            if lower.ends_with(tail) && s.len() > tail.len() {
                s = s[..s.len() - tail.len()].trim();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    s.to_owned()
}

/// What he says of the straight line to one agent ([`line_word`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LineWord {
    /// "Get me X": the name as he said it. Not `sure`: it is one only when an agent or a project has it.
    Get { name: String, sure: bool },
    /// "Back to you", "that's all for X".
    Leave,
    /// "Get me X" with a halt or a taking back after it: nobody is called.
    Unasked,
    /// A word for the line with words for somebody on both sides of it, or between two: none of them is sent.
    Middle(Box<LineWord>),
}

/// His word for the straight line, when it is a clause of its own: the word, what he said before it, and what after it.
/// Courtesy, a halt, a hold and a taking back beside it are nobody's words. `on`: the names of the agent he is on the line
/// with; with none there is nothing to leave, and only a "get me" at the start or alone opens one.
pub(crate) fn line_word(utterance: &str, on: &[&str]) -> Option<(LineWord, String, String)> {
    let pieces: Vec<&str> = utterance.split_inclusive(['.', ',', ';', '!', '?', '\u{2014}', '\n']).collect();
    let words = |piece: &&str| crate::voice_call::normalize_sentence(piece);
    let polite = |piece: &&str| words(piece).split_whitespace().all(|w| POLITE.contains(&w));
    let leaves = |piece: &&str| leaves_line(&words(piece), on);
    // "Yes. Get me X": on the line the "yes" is an answer to the agent; before a comma it only leads in.
    let leads_in = |piece: &&str| polite(piece) || (on.is_empty() || piece.ends_with(',')) && {
        let said = words(piece);
        let said: Vec<&str> = said.split_whitespace().collect();
        lead_in(&said).0 == said.len()
    };
    let bare = |part: &[&str]| part.iter().filter(|p| !polite(p)).copied().collect::<String>();
    let text = |part: &[&str]| {
        let said = bare(part);
        if said.is_empty() || is_halt(&said) || is_hold_phrase(&said) || takes_it_back(&said) { String::new() } else { part.concat().trim().to_owned() }
    };
    let found: Vec<(usize, LineWord)> =
        pieces.iter().enumerate().filter_map(|(i, p)| if leaves(p) { Some((i, LineWord::Leave)) } else { asked_for_agent(&words(p)).map(|get| (i, get)) }).collect();
    let ((first, word), (last, latest)) = (found.first()?, found.last()?);
    let led = *word != LineWord::Leave && pieces[..*first].iter().all(leads_in);
    if on.is_empty() && !led {
        return None;
    }
    let (before, after) = (if led { String::new() } else { text(&pieces[..*first]) }, text(&pieces[last + 1..]));
    let alone = before.is_empty() && after.is_empty();
    let between = found.windows(2).any(|two| !text(&pieces[two[0].0 + 1..two[1].0]).is_empty());
    let leaving = found.iter().any(|(_, w)| *w == LineWord::Leave);
    let rest = bare(&pieces[last + 1..]);
    // Two different words for the line: the last one counts only when nothing else is said. "Never mind" at the end takes back
    // what stands before the word as well.
    if between || !before.is_empty() && (takes_it_back(&rest) || is_halt(&rest)) && *latest == LineWord::Leave || !before.is_empty() && !after.is_empty() || !alone && found.iter().any(|(_, w)| w != latest) {
        let word = if leaving { LineWord::Leave } else { latest.clone() };
        return Some((LineWord::Middle(Box::new(word)), String::new(), String::new()));
    }
    let word = match latest {
        LineWord::Get { .. } if is_halt(&rest) || takes_it_back(&rest) => if leaving { LineWord::Leave } else { LineWord::Unasked },
        word => word.clone(),
    };
    Some((word, before, after))
}

/// Beside a word for the line these carry nothing for anybody.
const POLITE: &[&str] = &[
    "thanks", "thank", "you", "very", "much", "okay", "ok", "great", "cool", "good", "alright", "right", "well", "so", "now", "then", "please", "hey", "hi", "um", "uh", "perfect",
];

fn leaves_line(said: &str, on: &[&str]) -> bool {
    let words: Vec<&str> = said.split(' ').collect();
    let said = words[lead_in(&words).0..].join(" ");
    let said = [" now", " please"].iter().fold(said.as_str(), |s, tail| s.strip_suffix(tail).unwrap_or(s));
    let whom = ["thats all for ", "that is all for ", "that was all for ", "im done with "].iter().find_map(|head| said.strip_prefix(head));
    !on.is_empty()
        && (matches!(said, "back to you" | "go back to you" | "im back with you" | "take me back" | "take me back to you" | "get me back" | "get me back to you" | "put me back to you" | "thats all for")
            || whom.is_some_and(|whom| matches!(whom, "now" | "him" | "her" | "them") || is_name_of(whom, on)))
}

/// "Get me X", "put me through to X", "I want to talk to X directly", and nothing beside it. "Get me the numbers of X" is none.
fn asked_for_agent(said: &str) -> Option<LineWord> {
    const THROUGH: &[&str] = &["put me through to ", "connect me to ", "connect me with ", "patch me through to ", "hand me over to "];
    const TALK: &[&str] = &["i want to ", "id like to ", "i would like to ", "i need to ", "let me ", "can i ", "could i "];
    // A thing he wants, or a sentence that goes on: no name.
    const NO_NAME: &[&str] = &[
        "a", "an", "some", "any", "all", "every", "more", "my", "your", "our", "his", "their", "this", "that", "it", "you", "him", "her", "them", "me", "of", "on", "about", "for", "from", "in", "at",
        "to", "with", "and", "or", "if", "when", "what", "how", "who", "where", "why", "is", "are", "was", "out", "up", "there", "wrong", "started", "something", "everything", "numbers", "number",
        "status", "state", "update", "updates", "news", "report", "reports", "summary", "list", "details", "results", "answer", "answers",
    ];
    let words: Vec<&str> = said.split(' ').collect();
    let said = words[lead_in(&words).0..].join(" ");
    let directly = format!("{said} ").contains(" directly ");
    let said = said.replace(" directly", "");
    let said = [" please", " now", " on the line", " on the phone"].iter().fold(said.as_str(), |s, tail| s.strip_suffix(tail).unwrap_or(s));
    let talk = || TALK.iter().find_map(|head| said.strip_prefix(head)).and_then(|rest| ["talk to ", "talk with ", "speak to ", "speak with "].iter().find_map(|v| rest.strip_prefix(v)));
    let (name, sure) = match said.strip_prefix("get me ") {
        Some(name) => (name, !name.starts_with("the ")),
        None => THROUGH.iter().find_map(|head| said.strip_prefix(head)).map(|name| (name, true)).or_else(|| talk().map(|name| (name, directly)))?,
    };
    let name: Vec<&str> = name.split(' ').skip_while(|w| *w == "the").collect();
    (!name.is_empty() && name.len() <= 5 && !name.iter().any(|w| NO_NAME.contains(w))).then(|| LineWord::Get { name: name.join(" "), sure })
}

/// Whether he only says that what he said before was for her, whose seat is `her`.
pub(crate) fn says_it_was_for_her(utterance: &str, her: &str) -> bool {
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split(' ').filter(|w| !her.split('-').any(|name| name.eq_ignore_ascii_case(w))).collect();
    let (leads, said) = words.split_at(lead_in(&words).0);
    match said.join(" ").as_str() {
        "i was talking to you" | "im talking to you" | "i meant you" | "that was for you" | "i was asking you" => true,
        said => said == "you" && leads.iter().any(|w| matches!(*w, "yes" | "yeah" | "yep")),
    }
}

/// Whether he only tells the voice to wait or to be quiet.
pub(crate) fn is_halt(utterance: &str) -> bool {
    let norm = crate::voice_call::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = &words[lead_in(&words).0..];
    said.iter().any(|w| matches!(*w, "wait" | "stop" | "quiet" | "enough" | "shh")) && said.iter().all(|w| matches!(*w, "wait" | "stop" | "quiet" | "enough" | "shh" | "be" | "it" | "that" | "talking" | "please" | "now" | "no" | "okay"))
}

/// Whether every word of `said` belongs to one of these names, also heard a little wrong: "harbor paint" is not harbor.
pub(crate) fn is_name_of(said: &str, names: &[&str]) -> bool {
    let bare = strip_spoken_seat_qualifiers(said);
    let (key, words) = (compact_alnum(&bare), distinguishing_tokens(&bare));
    names.iter().any(|name| {
        let (own, parts) = (compact_alnum(name), distinguishing_tokens(name));
        levenshtein(&key, &own) * 4 <= own.len() || (!words.is_empty() && words.iter().all(|w| parts.iter().any(|p| token_similarity(w, p) >= 0.62)))
    })
}

/// Match a requested seat name (including speech mishearings like `"arbor neon"` -> `"harbor-neon"`,
/// `"LeadClaud"` -> `"lead-claude-next"`, `"the gpu AI lead"` -> `"gpu-ai-claude"`) strictly
/// against the active routing table seats.
///
/// Rejects nonexistent invented seats like `"fleet-democc-expert"` (Contract §5) because generic
/// tokens (`fleet`, `expert`, `seat`, `lead`) do not count as distinguishing matches!
pub(crate) fn match_seat_by_sound(requested: &str, valid_seats: &[String]) -> Option<String> {
    match seats_by_sound(requested, valid_seats).as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// The seats that fit the name equally well: one is a match, several are his to choose from.
pub(crate) fn seats_by_sound(requested: &str, valid_seats: &[String]) -> Vec<String> {
    let raw_req = requested.trim().trim_start_matches('@').trim();
    if raw_req.is_empty() || valid_seats.is_empty() {
        return Vec::new();
    }
    // 1. Exact case-insensitive match on raw or qualifier-stripped form.
    if let Some(exact) = valid_seats.iter().find(|s| s.eq_ignore_ascii_case(raw_req)) {
        return vec![exact.clone()];
    }
    let stripped = strip_spoken_seat_qualifiers(raw_req);
    let req = stripped.as_str();
    if req.is_empty() {
        return Vec::new();
    }
    if let Some(exact) = valid_seats.iter().find(|s| s.eq_ignore_ascii_case(req)) {
        return vec![exact.clone()];
    }
    // 2. Compact alphanumeric match (handles "LeadClaud" vs "lead-claude", "lead claude next").
    let req_compact = compact_alnum(req);
    if req_compact.len() < 3 {
        return Vec::new();
    }
    if let Some(hit) = valid_seats.iter().find(|s| compact_alnum(s) == req_compact) {
        return vec![hit.clone()];
    }
    // 3. Distinguishing-token + phonetic/edit-distance scoring.
    let req_tokens = distinguishing_tokens(req);
    if req_tokens.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(f64, &String)> = Vec::new();
    for seat in valid_seats {
        let seat_tokens = distinguishing_tokens(seat);
        if seat_tokens.is_empty() {
            continue;
        }
        let score = sound_match_score(&req_compact, &req_tokens, &compact_alnum(seat), &seat_tokens);
        if score >= 0.72 {
            scored.push((score, seat));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let best = scored.first().map_or(0.0, |(score, _)| *score);
    scored.into_iter().take_while(|(score, _)| best - score < 0.08).map(|(_, seat)| seat.clone()).collect()
}

pub(crate) fn compact_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn distinguishing_tokens(s: &str) -> Vec<String> {
    const GENERIC: &[&str] = &["fleet", "expert", "seat", "lead", "agent", "worker", "platform", "inc"];
    let mut raw: Vec<String> = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    // Split camelCase / glued tokens like "LeadClaud" -> ["lead", "claud"].
    if raw.len() == 1 {
        let mut split_camel = Vec::new();
        let mut cur = String::new();
        for ch in s.chars().filter(|c| c.is_ascii_alphanumeric()) {
            if ch.is_uppercase() && !cur.is_empty() {
                split_camel.push(cur.to_ascii_lowercase());
                cur.clear();
            }
            cur.push(ch);
        }
        if !cur.is_empty() {
            split_camel.push(cur.to_ascii_lowercase());
        }
        if split_camel.len() > 1 {
            raw = split_camel;
        }
    }
    raw.into_iter()
        .filter(|t| !GENERIC.contains(&t.as_str()))
        .collect()
}

fn sound_match_score(
    req_compact: &str,
    req_tokens: &[String],
    seat_compact: &str,
    seat_tokens: &[String],
) -> f64 {
    // Every distinguishing token of the request must find a strong match in the seat's distinguishing tokens.
    let mut sum = 0.0;
    for rt in req_tokens {
        let best_tok = seat_tokens
            .iter()
            .map(|st| token_similarity(rt, st))
            .fold(0.0_f64, f64::max);
        if best_tok < 0.62 {
            return 0.0;
        }
        sum += best_tok;
    }
    let avg = sum / (req_tokens.len() as f64);
    // Bonus when compact form is a strong prefix or close edit match (e.g., "leadclaud" vs "leadclaudenext").
    let compact_bonus = if seat_compact.starts_with(req_compact) || req_compact.starts_with(seat_compact) {
        0.10
    } else if phonetic_key(req_compact) == phonetic_key(seat_compact) {
        0.12
    } else {
        0.0
    };
    (avg + compact_bonus).min(1.0)
}

fn token_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.len() >= 4 && b.len() >= 4 && (b.ends_with(a) || a.ends_with(b) || b.starts_with(a) || a.starts_with(b)) {
        let min_l = a.len().min(b.len()) as f64;
        let max_l = a.len().max(b.len()) as f64;
        return 0.68 + 0.30 * (min_l / max_l);
    }
    let (key, shorter) = (phonetic_key(a), a.len().min(b.len()));
    if key == phonetic_key(b) && (key.len() >= 3 || key.len() == 2 && shorter >= 4) {
        return 0.85;
    }
    // One letter of a short word makes another word: "when" is not Wren, and "one" is not Neon.
    if shorter < 5 {
        return 0.0;
    }
    let dist = levenshtein(a, b);
    let max_l = a.len().max(b.len()).max(1);
    1.0 - (dist as f64 / max_l as f64)
}

/// Simple consonant-skeleton phonetic key for ASR mishearings ("claud" == "claude", "arbor" ~ "harbor").
fn phonetic_key(s: &str) -> String {
    let mut out = String::new();
    let mut prev = '\0';
    for ch in s.chars() {
        let mapped = match ch {
            'c' | 'k' | 'q' => 'k',
            'z' => 's',
            'p' | 'b' => 'b',
            't' | 'd' => 't',
            'g' | 'j' => 'g',
            'v' | 'f' => 'f',
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'h' | 'w' => continue,
            other => other,
        };
        if mapped != prev {
            out.push(mapped);
            prev = mapped;
        }
    }
    out
}

pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Result of a streaming SSE chat completion call.
#[derive(Clone)]
pub(crate) enum StreamOutcome {
    Complete,
    FailedBeforeFirstSentence(String),
    FailedMidStream(String),
}

/// Stream an OpenAI-compatible `/v1/chat/completions` SSE request over plain `http://`.
///
/// - Enforces `first_timeout` until the caller signals `got_first_sentence()` returns true.
/// - Once the first sentence has been emitted, enforces `total_timeout` (20 s) for the remainder.
/// - Handles HTTP/1.1 chunked transfer-encoding, plain SSE, AND non-streaming JSON responses
///   (if a mock or server ignores `stream: true`).
pub(crate) fn stream_chat_completion(
    endpoint: &str,
    body: &Value,
    headers: &[(String, String)],
    first_timeout: Duration,
    total_timeout: Duration,
    on_delta: impl FnMut(&str) -> bool,
) -> StreamOutcome {
    stream_while(endpoint, body, headers, first_timeout, total_timeout, || true, on_delta)
}

/// The same, given up as soon as `wanted` says no: the connection closes and the model stops writing.
fn stream_while(
    endpoint: &str,
    body: &Value,
    headers: &[(String, String)],
    first_timeout: Duration,
    total_timeout: Duration,
    wanted: impl Fn() -> bool,
    mut on_delta: impl FnMut(&str) -> bool,
) -> StreamOutcome {
    let Some(first_deadline) = Deadline::after(first_timeout) else {
        return StreamOutcome::FailedBeforeFirstSentence("invalid timeout".into());
    };
    let Some(total_deadline) = Deadline::after(total_timeout.max(first_timeout)) else {
        return StreamOutcome::FailedBeforeFirstSentence("invalid total timeout".into());
    };

    let mut stream = match open_http_post(endpoint, &body.to_string(), headers, first_deadline) {
        Ok(s) => s,
        Err(e) => return StreamOutcome::FailedBeforeFirstSentence(e.to_string()),
    };

    let mut reader = BufReader::new(&mut stream);
    let mut status_line = String::new();
    let _ = reader.get_mut().set_read_timeout(Some(first_deadline.remaining().max(Duration::from_millis(10))));
    if let Err(e) = reader.read_line(&mut status_line) {
        return StreamOutcome::FailedBeforeFirstSentence(e.to_string());
    }
    let status = status_line.split_whitespace().nth(1).unwrap_or("");
    if status != "200" {
        return StreamOutcome::FailedBeforeFirstSentence(format!("HTTP {status}"));
    }

    let mut chunked = false;
    let mut is_sse = false;
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let rem = first_deadline.remaining();
        if rem.is_zero() {
            return StreamOutcome::FailedBeforeFirstSentence("timeout reading headers".into());
        }
        let _ = reader.get_mut().set_read_timeout(Some(rem));
        match reader.read_line(&mut line) {
            Ok(0) => return StreamOutcome::FailedBeforeFirstSentence("eof in headers".into()),
            Ok(_) => {
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let val = v.trim();
                    if k.eq_ignore_ascii_case("transfer-encoding")
                        && val.to_ascii_lowercase().contains("chunked")
                    {
                        chunked = true;
                    } else if k.eq_ignore_ascii_case("content-type")
                        && val.to_ascii_lowercase().contains("text/event-stream")
                    {
                        is_sse = true;
                    } else if k.eq_ignore_ascii_case("content-length") {
                        content_length = val.parse().ok();
                    }
                }
            }
            Err(e) => return StreamOutcome::FailedBeforeFirstSentence(e.to_string()),
        }
    }

    // If server returned a non-SSE JSON body (e.g. a server ignoring stream:true), parse it whole.
    if !is_sse && !chunked && content_length.is_some() {
        let len = content_length.unwrap_or(0).min(4 * 1024 * 1024);
        let mut raw = vec![0u8; len];
        let rem = first_deadline.remaining();
        if rem.is_zero() {
            return StreamOutcome::FailedBeforeFirstSentence("timeout".into());
        }
        let _ = reader.get_mut().set_read_timeout(Some(rem));
        if let Err(e) = reader.read_exact(&mut raw) {
            return StreamOutcome::FailedBeforeFirstSentence(e.to_string());
        }
        if let Ok(parsed) = serde_json::from_slice::<Value>(&raw) {
            if let Some(text) = parsed
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
            {
                let _ = on_delta(text);
                return StreamOutcome::Complete;
            }
        }
        // Maybe it sent SSE without setting Content-Type: text/event-stream!
        let text = String::from_utf8_lossy(&raw);
        let mut any = false;
        for line in text.lines() {
            if let Some(delta) = parse_sse_line(line) {
                any = true;
                let _ = on_delta(&delta);
            }
        }
        return if any {
            StreamOutcome::Complete
        } else {
            StreamOutcome::FailedBeforeFirstSentence("unreadable response body".into())
        };
    }

    let mut had_first = false;
    let mut saw_done = false;
    let mut sse_buf = String::new();
    let mut handle_text = |chunk_str: &str, had_first: &mut bool, saw_done: &mut bool| -> bool {
        sse_buf.push_str(chunk_str);
        while let Some(nl) = sse_buf.find('\n') {
            let line = sse_buf[..nl].trim_end_matches('\r').to_owned();
            sse_buf.drain(..=nl);
            if let Some(data) = line.strip_prefix("data:") {
                let trimmed = data.trim();
                if trimmed == "[DONE]" {
                    *saw_done = true;
                    return true;
                }
                if let Some(delta) = parse_sse_data(trimmed) {
                    if !delta.is_empty() && on_delta(&delta) {
                        *had_first = true;
                    }
                }
            }
        }
        false
    };

    if chunked {
        loop {
            if !wanted() {
                return StreamOutcome::FailedMidStream("nobody wants it any more".into());
            }
            let dl = if had_first { total_deadline } else { first_deadline };
            let rem = dl.remaining();
            if rem.is_zero() {
                return if had_first {
                    StreamOutcome::FailedMidStream("stream timeout".into())
                } else {
                    StreamOutcome::FailedBeforeFirstSentence("first sentence timeout".into())
                };
            }
            let _ = reader.get_mut().set_read_timeout(Some(rem));
            let mut size_line = String::new();
            match reader.read_line(&mut size_line) {
                Ok(0) => break,
                Ok(_) => {
                    let hex = size_line.trim().split(';').next().unwrap_or("").trim();
                    let Ok(sz) = usize::from_str_radix(hex, 16) else {
                        if had_first {
                            return StreamOutcome::FailedMidStream("bad chunk size".into());
                        }
                        return StreamOutcome::FailedBeforeFirstSentence("bad chunk size".into());
                    };
                    if sz == 0 {
                        saw_done = true;
                        break;
                    }
                    let mut chunk = vec![0u8; sz];
                    if let Err(e) = reader.read_exact(&mut chunk) {
                        return if had_first {
                            StreamOutcome::FailedMidStream(e.to_string())
                        } else {
                            StreamOutcome::FailedBeforeFirstSentence(e.to_string())
                        };
                    }
                    let mut crlf = [0u8; 2];
                    let _ = reader.read_exact(&mut crlf);
                    let s = String::from_utf8_lossy(&chunk);
                    if handle_text(&s, &mut had_first, &mut saw_done) {
                        break;
                    }
                }
                Err(e) => {
                    return if had_first {
                        StreamOutcome::FailedMidStream(e.to_string())
                    } else {
                        StreamOutcome::FailedBeforeFirstSentence(e.to_string())
                    };
                }
            }
        }
    } else {
        loop {
            if !wanted() {
                return StreamOutcome::FailedMidStream("nobody wants it any more".into());
            }
            let dl = if had_first { total_deadline } else { first_deadline };
            let rem = dl.remaining();
            if rem.is_zero() {
                return if had_first {
                    StreamOutcome::FailedMidStream("stream timeout".into())
                } else {
                    StreamOutcome::FailedBeforeFirstSentence("first sentence timeout".into())
                };
            }
            let _ = reader.get_mut().set_read_timeout(Some(rem));
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if handle_text(&line, &mut had_first, &mut saw_done) {
                        break;
                    }
                }
                Err(e) => {
                    return if had_first {
                        StreamOutcome::FailedMidStream(e.to_string())
                    } else {
                        StreamOutcome::FailedBeforeFirstSentence(e.to_string())
                    };
                }
            }
        }
    }

    // Flush any final non-newline-terminated line (e.g. non-SSE JSON without Content-Length).
    if !sse_buf.trim().is_empty() {
        if let Some(delta) = parse_sse_line(sse_buf.trim()) {
            if on_delta(&delta) {
                had_first = true;
            }
        } else if let Ok(parsed) = serde_json::from_str::<Value>(sse_buf.trim()) {
            if let Some(text) = parsed.pointer("/choices/0/message/content").and_then(Value::as_str) {
                if on_delta(text) {
                    had_first = true;
                }
                saw_done = true;
            }
        }
    }
    if (is_sse || chunked) && !saw_done {
        return if had_first {
            StreamOutcome::FailedMidStream("unexpected eof".into())
        } else {
            StreamOutcome::FailedBeforeFirstSentence("unexpected eof".into())
        };
    }
    StreamOutcome::Complete
}

/// Answers asked for while he is silent, before the silence is long enough to end his turn. A try holds the text the model
/// writes and nothing else: no row, no directive carried out, nothing said, until his turn asks the very same question and
/// takes the text over. Tries carry rising numbers: a newer one, or a turn with another question, overtakes the one before it.
#[derive(Default)]
pub(crate) struct Tries {
    slot: Mutex<(u64, Option<Arc<Try>>)>,
}

pub(crate) struct Try {
    question: String,
    text: Mutex<TryText>,
    grew: Condvar,
}

#[derive(Default)]
struct TryText {
    deltas: Vec<String>,
    ended: Option<StreamOutcome>,
    overtaken: bool,
}

impl Tries {
    /// Try number `no` asks `question`; none only overtakes. Nothing comes of a number that is itself overtaken.
    pub(crate) fn begin(&self, no: u64, question: Option<String>) -> Option<Arc<Try>> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if no <= slot.0 {
            return None;
        }
        slot.0 = no;
        if let Some(old) = slot.1.take() {
            old.overtake();
        }
        slot.1 = question.map(|question| Arc::new(Try { question, text: Mutex::default(), grew: Condvar::new() }));
        slot.1.clone()
    }

    pub(crate) fn take(&self, question: &str) -> Option<Arc<Try>> {
        let one = self.slot.lock().unwrap_or_else(|e| e.into_inner()).1.take()?;
        let useless = {
            let text = one.text();
            text.overtaken
                || matches!(text.ended, Some(StreamOutcome::FailedBeforeFirstSentence(_) | StreamOutcome::FailedMidStream(_)))
                || matches!(text.ended, Some(StreamOutcome::Complete)) && !answers(&text.deltas)
        };
        if useless || one.question != question {
            one.overtake();
            return None;
        }
        Some(one)
    }
}

/// Whether a whole model text holds anything to say or to do: `@quiet` and nothing at all are no answer.
fn answers(deltas: &[String]) -> bool {
    let (mut parser, mut events) = (TalkStreamParser::new(), Vec::new());
    for delta in deltas {
        parser.push(delta, &mut events);
    }
    parser.finish(&mut events);
    events.iter().any(|event| !matches!(event, StreamEvent::Directive(Directive::Quiet)))
}

impl Try {
    fn text(&self) -> std::sync::MutexGuard<'_, TryText> {
        self.text.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn overtake(&self) {
        self.text().overtaken = true;
        self.grew.notify_all();
    }

    /// Ask the model and keep what it writes, until it is done or the try is overtaken.
    pub(crate) fn run(&self, gate: &LlmGate, target: (String, Vec<(String, String)>), body: &Value, first: Duration, total: Duration) {
        // His own turns go first: a try takes a free place or none.
        let outcome = match gate.try_acquire() {
            None => StreamOutcome::FailedBeforeFirstSentence("voice line busy".into()),
            Some(_permit) => stream_while(&target.0, body, &target.1, first, total, || !self.text().overtaken, |delta| {
                self.text().deltas.push(delta.to_owned());
                self.grew.notify_all();
                true
            }),
        };
        self.text().ended = Some(outcome);
        self.grew.notify_all();
    }

    /// Read along as if the model wrote it now; `on_delta` as in [`stream_chat_completion`].
    pub(crate) fn follow(&self, first: Duration, total: Duration, mut on_delta: impl FnMut(&str) -> bool) -> StreamOutcome {
        let (started, mut at, mut had_first) = (Instant::now(), 0, false);
        let mut text = self.text();
        loop {
            if text.overtaken {
                return StreamOutcome::FailedBeforeFirstSentence("overtaken".into());
            }
            if let Some(delta) = text.deltas.get(at).cloned() {
                drop(text);
                at += 1;
                had_first |= on_delta(&delta);
                text = self.text();
                continue;
            }
            if let Some(ended) = &text.ended {
                return match ended {
                    StreamOutcome::FailedMidStream(why) if !had_first => StreamOutcome::FailedBeforeFirstSentence(why.clone()),
                    ended => ended.clone(),
                };
            }
            let rest = if had_first { total.max(first) } else { first }.saturating_sub(started.elapsed());
            if rest.is_zero() {
                let why = "timeout".to_owned();
                return if had_first { StreamOutcome::FailedMidStream(why) } else { StreamOutcome::FailedBeforeFirstSentence(why) };
            }
            text = self.grew.wait_timeout(text, rest).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// The first sentence the model writes, as soon as it is whole; none when it is overtaken, fails or writes only directives.
    pub(crate) fn first_sentence(&self, limit: Duration) -> Option<String> {
        let (started, mut at) = (Instant::now(), 0);
        let (mut parser, mut events) = (TalkStreamParser::new(), Vec::new());
        let mut text = self.text();
        loop {
            if text.overtaken {
                return None;
            }
            let ended = match (text.deltas.get(at), &text.ended) {
                (Some(delta), _) => {
                    at += 1;
                    parser.push(delta, &mut events);
                    false
                }
                (None, Some(StreamOutcome::Complete)) => {
                    parser.finish(&mut events);
                    true
                }
                (None, Some(_)) => return None,
                (None, None) => {
                    let rest = limit.saturating_sub(started.elapsed());
                    if rest.is_zero() {
                        return None;
                    }
                    text = self.grew.wait_timeout(text, rest).unwrap_or_else(|e| e.into_inner()).0;
                    continue;
                }
            };
            let said = events.drain(..).find_map(|event| match event {
                StreamEvent::Sentence(said) => Some(said),
                StreamEvent::Directive(_) => None,
            });
            if said.is_some() || ended {
                return said;
            }
        }
    }
}

fn parse_sse_line(line: &str) -> Option<String> {
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" {
        return None;
    }
    parse_sse_data(data)
}

fn parse_sse_data(data: &str) -> Option<String> {
    let val: Value = serde_json::from_str(data).ok()?;
    let choice = val.get("choices")?.as_array()?.first()?;
    choice
        .pointer("/delta/content")
        .or_else(|| choice.pointer("/message/content"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn open_http_post(
    url: &str,
    body: &str,
    headers: &[(String, String)],
    deadline: Deadline,
) -> io::Result<TcpStream> {
    let bad = |why: &str| io::Error::new(ErrorKind::InvalidInput, why.to_owned());
    let rest = url.strip_prefix("http://").ok_or_else(|| bad("only http:// supported"))?;
    let (host, path) = rest
        .split_once('/')
        .map_or((rest, "/".to_owned()), |(h, p)| (h, format!("/{p}")));
    if host.is_empty()
        || host.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'?' | b'#'))
        || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(bad("invalid url"));
    }
    let address = if host.contains(':') { host.to_owned() } else { format!("{host}:80") };
    let addr: SocketAddr = address
        .parse()
        .ok()
        .or_else(|| address.to_socket_addrs().ok().and_then(|mut it| it.next()))
        .ok_or_else(|| io::Error::new(ErrorKind::AddrNotAvailable, "unresolved host"))?;
    let rem = deadline.remaining();
    if rem.is_zero() {
        return Err(ErrorKind::TimedOut.into());
    }
    let mut s = TcpStream::connect_timeout(&addr, rem)?;
    let _ = s.set_nodelay(true);
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nConnection: close\r\n"
    );
    for (k, v) in headers {
        if k.is_empty() || k.bytes().any(|b| b <= 0x20 || b == b':') || v.bytes().any(|b| b == b'\r' || b == b'\n') {
            return Err(bad("invalid header"));
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut req = head.into_bytes();
    req.extend_from_slice(body.as_bytes());
    let mut pending = req.as_slice();
    while !pending.is_empty() {
        let rem = deadline.remaining();
        if rem.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        s.set_write_timeout(Some(rem))?;
        match s.write(pending) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => pending = &pending[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn talk_stream_parser_emits_first_sentence_early_and_holds_at_lines() {
        let mut p = TalkStreamParser::new();
        let mut ev = Vec::new();
        p.push("Let me check ", &mut ev);
        assert!(ev.is_empty());
        p.push("the landings. ", &mut ev);
        assert_eq!(ev, vec![StreamEvent::Sentence("Let me check the landings.".into())]);
        ev.clear();
        // Partial @loo must NEVER emit as spoken text.
        p.push("@loo", &mut ev);
        assert!(ev.is_empty(), "partial @ line must be held: {ev:?}");
        p.push("k landed PROJECT|all\n", &mut ev);
        assert_eq!(
            ev,
            vec![StreamEvent::Directive(Directive::Look(LookCmd {
                kind: LookKind::Landed,
                arg: "all".into(),
            }))]
        );
        ev.clear();
        // Unknown @ lines are dropped and never spoken.
        p.push("@bogus something\n", &mut ev);
        p.finish(&mut ev);
        assert!(ev.is_empty(), "unknown @ line must be dropped: {ev:?}");
    }

    #[test]
    fn talk_stream_parser_cleans_markdown_hex_ids_and_sloppy_directives() {
        let mut p = TalkStreamParser::new();
        let mut ev = Vec::new();
        p.push("<think>secret plan</think>**Row a072830f** landed 3.5 MB/s.\n", &mut ev);
        p.push("@pass SEAT|fleet-demohc-expert check backlog\n", &mut ev);
        p.push("@look tasks --lander\n", &mut ev);
        p.push("@look lead project-a\n", &mut ev);
        p.push("@look said voice line\n", &mut ev);
        p.push("@look agents all\n", &mut ev); // 4th look -> dropped (max 3!)
        p.finish(&mut ev);

        assert_eq!(ev[0], StreamEvent::Sentence("Row landed 3.5 MB/s.".into()));
        let looks: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, StreamEvent::Directive(Directive::Look(_))))
            .collect();
        let passes: Vec<_> = ev
            .iter()
            .filter(|e| matches!(e, StreamEvent::Directive(Directive::Pass(_))))
            .collect();
        assert_eq!(looks.len(), 3, "max 3 look lines per turn: {ev:?}");
        assert_eq!(passes.len(), 1, "max 1 pass line per turn: {ev:?}");
        assert_eq!(
            passes[0],
            &StreamEvent::Directive(Directive::Pass(PassCmd {
                target: "fleet-demohc-expert".into(),
                reason: "check backlog".into(),
            }))
        );
        assert_eq!(
            looks[0],
            &StreamEvent::Directive(Directive::Look(LookCmd {
                kind: LookKind::Tasks,
                arg: "lander".into(),
            }))
        );
    }

    #[test]
    fn a_word_for_the_line_is_known_and_what_he_says_beside_it_is_kept() {
        let on = ["harbor-claude", "Harbor"];
        let get = |name: &str, sure| LineWord::Get { name: name.into(), sure };
        let is = |said: &str, on: &[&str], word: LineWord, before: &str, after: &str| assert_eq!(line_word(said, on), Some((word, before.into(), after.into())), "{said}");
        is("Get me the harbor lead, please.", &[], get("harbor lead", false), "", "");
        is("Okay, could you put me through to Harbor?", &[], get("harbor", true), "", "");
        is("I want to talk to the harbor directly.", &[], get("harbor", true), "", "");
        is("Get me Harbor. Is the gate painted?", &[], get("harbor", true), "", "Is the gate painted?");
        is("Yes. Get me the orchard.", &on, get("orchard", false), "Yes.", "");
        is("Paint it blue. That's all for Harbor, thank you.", &on, LineWord::Leave, "Paint it blue.", "");
        is("Okay, back to you. What landed?", &on, LineWord::Leave, "", "What landed?");
        for said in ["Get me the numbers of harbor.", "Get me an update on the harbor.", "Don't get me wrong.", "I want to talk to you directly.", "Get me harbor and tell them to stop."] {
            assert_eq!(line_word(said, &[]), None, "{said}");
        }
        for said in ["Yes.", "I give it back to you tomorrow.", "That's all for the paint shop.", "Tell the lead to stop."] {
            assert_eq!(line_word(said, &on), None, "{said}");
        }
        let torn = |word| LineWord::Middle(Box::new(word));
        is("Paint it blue. Back to you. What landed?", &on, torn(LineWord::Leave), "", "");
        is("Paint it blue. Get me the orchard. Is it dry?", &on, torn(get("orchard", false)), "", "");
        for end in ["Never mind.", "Stop."] {
            is(&format!("Paint it blue. Back to you. {end}"), &on, torn(LineWord::Leave), "", "");
        }
        is("Back to you. Get me the orchard.", &on, get("orchard", false), "", "");
        is("Stop. Back to you, hold on.", &on, LineWord::Leave, "", "");
        is("Get me Harbor. Stop.", &[], LineWord::Unasked, "", "");
        is("Yes. Get me Harbor, never mind.", &on, LineWord::Unasked, "Yes.", "");
        is("Back to you. Get me Harbor. Stop.", &on, LineWord::Leave, "", "");
        for said in ["Paint the gate. Get me harbor.", "Paint the gate. Get me harbor. Then look.", "Back to you."] {
            assert_eq!(line_word(said, &[]), None, "{said}");
        }
        assert!(is_halt("Wait, stop.") && is_halt("Stop it, please.") && !is_halt("No.") && !is_halt("Stop the build."));
        assert!(is_name_of("flower pot", &["flowerpot"]) && is_name_of("arbor", &["harbor-claude"]) && !is_name_of("harbor paint", &["harbor"]));
    }

    #[test]
    fn match_seat_by_sound_matches_mishearings_and_rejects_nonexistent_seats() {
        let table = vec![
            "beta-claude-next".to_owned(),
            "fleet-demohc-expert".to_owned(),
            "fleet-demobd-expert".to_owned(),
            "harbor-neon".to_owned(),
            "project-a-platform-claude".to_owned(),
        ];
        assert_eq!(
            match_seat_by_sound("arbor neon", &table).as_deref(),
            Some("harbor-neon")
        );
        assert_eq!(
            match_seat_by_sound("BetaClaud", &table).as_deref(),
            Some("beta-claude-next")
        );
        // Nonexistent seat names must NEVER match land/seats expert!
        assert_eq!(match_seat_by_sound("fleet-democc-expert", &table), None);
        assert_eq!(match_seat_by_sound("ghost-404", &table), None);
        // A common word is no name: his order would go out in his name to an agent he did not name.
        let short = ["harbor-neon", "wren-codex"].map(str::to_owned);
        for word in ["when", "one", "new", "anyone", "run", "them"] {
            assert_eq!(match_seat_by_sound(word, &short), None, "{word}");
        }
        assert_eq!(match_seat_by_sound("kodex", &short).as_deref(), Some("wren-codex"));
        let ai_table = vec!["lead-seat".to_owned(), "gpu-ai-claude".to_owned(), "cellar-claude".to_owned()];
        for spoken in ["gpu ai", "gpu-ai", "the gpu AI lead"] {
            assert_eq!(match_seat_by_sound(spoken, &ai_table).as_deref(), Some("gpu-ai-claude"), "{spoken}");
        }
        assert_eq!(classify_pass_policy("Have gpu ai check the build.", &ai_table), PassPolicy::OwnerPass);
        assert_eq!(classify_pass_policy("Have the gpu AI lead check the build.", &ai_table), PassPolicy::OwnerPass);
    }

    #[test]
    fn talk_stream_parser_drops_json_blocks_across_chunks() {
        let mut p = TalkStreamParser::new();
        let mut ev = Vec::new();
        p.push("```json\n{\"action\":\"answer\",", &mut ev);
        p.push("\"say\":\"All green. Done.\"}\n```", &mut ev);
        p.finish(&mut ev);
        assert!(p.saw_json(), "parser must record dropped JSON");
        assert!(ev.is_empty(), "JSON must never emit spoken events: {ev:?}");
    }

    #[test]
    fn cut_sentence_and_small_talk_guards_match_contract_turns() {
        assert!(is_cut_sentence("And just making sure any changes I'm requesting are being"));
        assert!(is_cut_sentence("And just making sure any changes I'm requesting are being."));
        assert!(is_cut_sentence("Can you check the"));
        assert!(!is_cut_sentence("Hey, can you hear me?"));
        assert!(!is_cut_sentence("What are you still waiting for?"));
        assert!(!is_cut_sentence("Ask the project-a lead and the project-b lead when their next release is."));
        assert!(!is_cut_sentence("Thanks, that's all."));

        assert!(is_pure_small_talk("Hey, can you hear me?"));
        assert!(is_pure_small_talk("Thanks, that's all."));
        assert!(is_pure_small_talk("Okay, thanks."));
        assert!(!is_pure_small_talk("Ask the lead when the next release comes out."));
        assert!(!is_pure_small_talk("The voice line is too quiet."));
        assert!(!is_pure_small_talk("How many things landed in the last hour?"));

        assert!(instead_of_about(
            "Actually, instead of release timing, check what is open.",
            "When is the orchard release?",
            "asked lead-seat: When is the orchard release?",
        ));
        assert!(!instead_of_about(
            "Why did it use HTTP instead of a socket?",
            "When is the orchard release?",
            "asked lead-seat: When is the orchard release?",
        ));
        assert!(!is_question_change_or_drop("Why did it use HTTP instead of a socket?"));
        // danger: reached-people: a side remark closes his open question, and the lead's answer is never told
        for (words, closes) in [
            ("Instead of asking the lead, check what is open.", true),
            ("Check what is open instead of asking him.", true),
            ("Instead of the orchard release, ask about the harbor one.", true),
            ("Actually, instead of that, look at the tests.", true),
            ("Tell the worker to fix it now instead of waiting for the review.", false),
            ("Why did it restart instead of checking the lock?", false),
            ("Use the small model instead of a big one for the release page.", false),
            ("Why a file instead of a table? And how is the release going?", false),
        ] {
            assert_eq!(instead_of_about(words, "When is the orchard release?", "asked lead-seat"), closes, "{words}");
        }
    }

    // danger: reached-people: a row stands in his name that he did not order, and an agent acts on it
    #[test]
    fn only_an_order_of_his_goes_out_as_his_word() {
        let names: Vec<String> = ["fleet-demohc-expert", "worker-one", "harbor-neon", "orchard-inc", "orchard", "meadow"].map(str::to_owned).to_vec();
        let his = [
            "Tell the fleet lead the README has to be half as long.",
            "Tell the lead I want the README shorter.",
            "please let orchard know that friday is fine",
            "Let the lead know the build is green.",
            "ask neon to stop the tests",
            "Ask the lead to check the release queue.",
            "And ask the front person to widen the buttons.",
            "okay and pass that on to the lead",
            "Pass on to the lead that we should pause merges.",
            "Can you tell the lead to hold the release?",
            "I want you to tell harbor neon to stop.",
            "The readme is too long, so tell the lead to halve it.",
            "I think it is too long so tell the lead to halve it.",
            "Fix the lander and tell the lead.",
            "Go ahead and tell him to ship it.",
            "Never mind that. Tell the lead to ship.",
            "Please have worker one fix the flaky drain test.",
            "Have worker-one do a fresh run.",
            "Have the lead look at it.",
            "have neon rerun the drain test",
            "Tell the lead to forget it.",
            "Tell the lead never mind the release.",
        ];
        for words in his {
            assert_eq!(classify_pass_policy(words, &names), PassPolicy::OwnerPass, "{words}");
        }
        let not_his = [
            "Can you tell me how meadow is doing?",
            "Tell me everything.",
            "tell me about the lead",
            "I can't tell.",
            "I can\u{2019}t tell the lead from the seat.",
            "Did you tell him?",
            "Should I tell him to stop?",
            "I told the lead to ship it.",
            "I already told him, tell the lead to stop was what he said.",
            "He said tell the lead to stop.",
            "He said, tell the lead to stop.",
            "Did he ask you to stop the tests?",
            "He said pass on that.",
            "I'll pass on that.",
            "Tell him to stop?",
            "Can you tell if the tests are green?",
            "Let me know when it's done.",
            "let us know when it is out",
            "Ask me later.",
            "I would ask the lead if I knew his name.",
            "Tell me what the lead said.",
            "We need to tell the lead to stop at some point",
            "When I said tell the lead to stop I was joking.",
            "Ask the lead when the next release comes out.",
            "Ask the lead what to do.",
            "have meadow and orchard landed anything",
            "Have a look at the lander.",
            "Do we have the lead on the line?",
            "Have you told the lead?",
            "He should fix it and tell the lead.",
            "Don't forget to tell the lead.",
            "Actually, instead of release timing, check what is open.",
            "The voice line is too quiet.",
        ];
        for words in not_his {
            assert_eq!(classify_pass_policy(words, &names), PassPolicy::FrontQuestion, "{words}");
        }
        let nobodys = [
            "Don't tell the lead yet.",
            "Please don\u{2019}t tell the lead to stop.",
            "do not let the lead know",
            "Never ask worker one to deploy.",
            "Never mind that question, drop it.",
            "No, leave it! Drop it. Good boy.",
            "Don\u{2019}t ask the lead.",
            "Tell the lead to stop the tests. No, wait, never mind.",
            "Ask neon to rerun the drain test, actually forget it",
            "Tell the lead to hold the release. Scratch that, please.",
            "Hey, can you hear me?",
            "Hold on.",
        ];
        for words in nobodys {
            assert_eq!(classify_pass_policy(words, &names), PassPolicy::Drop, "{words}");
        }
        for words in ["Tell him we are nearly there.", "Okay, let them know.", "Tell her that Friday is fine.", "Pass that on to them.", "Ask him when he is coming.", "Ask him to tell the lead."] {
            assert!(hands_to_him(words, &names), "{words}");
        }
        for words in ["Tell the lead he is late.", "Tell them all to stop.", "Tell everybody we ship.", "Pass them on to the lead.", "Tell the lead, and tell him to hurry.", "Did you tell him?", "Don't tell him."] {
            assert!(!hands_to_him(words, &names), "{words}");
        }
        assert_eq!(hand_on("Ask the lead when the next release comes out.", &names), HandOn::Question);
        assert!(instead_of_about(
            "Actually, instead of release timing, check what is open.",
            "release timing",
            "asked lead-seat: when is the release?",
        ));
        assert!(is_question_change_or_drop("Actually, ask them about the harbor one."));
        assert!(!is_question_change_or_drop("Tell Monty to cancel that deploy."), "an order to somebody closed his open question");
        assert!(is_question_change_or_drop("Cancel that, and ask the lead about the harbor."));
        assert!(!is_question_change_or_drop("What is actually open on the lander?"), "the answer still out would never be told");
        assert!(!is_question_change_or_drop("Tell the worker to use JSON instead of YAML."), "unrelated instead of must not drop open questions");
        for words in ["Hold on.", "okay, hold on a second", "Hold on, let me cross the street."] {
            assert!(is_hold_phrase(words), "{words}");
        }
        for words in ["Hold on that release.", "Hold on, what did the lead say?"] {
            assert!(!is_hold_phrase(words), "{words}");
        }
    }

    // danger: reached-people: he is told he will be reminded and nobody reminds him
    #[test]
    fn what_he_wants_to_be_told_later_is_known_and_a_promise_of_hers_is_one() {
        for (words, reminded) in [
            ("Could you remind me to water the ferns tomorrow?", true),
            ("Remind me to ring the dentist at nine.", true),
            ("Keep an eye on the print queue for me tonight.", false),
            ("Let me know when the next build is out.", false),
            ("Okay, can you please tell me when the kiln is done?", false),
            ("Watch the oven timer for me.", false), ("Could you remind me? To water the ferns tomorrow.", true),
            ("Let me know if the glaze cracks.", false), ("Tell me as soon as the kiln cools.", false), ("Let me know once it has cooled.", false),
        ] {
            assert_eq!(wants_telling(words), Some(reminded), "{words}");
        }
        for words in [
            "Remind me what we said about the ferns.", "Tell me when it was.", "Tell me when the next build is.", "Can you tell me when the next train to the city leaves?", "Let me know.",
            "Don't remind me.", "Remind me to ring the dentist. Never mind.", "Watch this space.", "Tell me if the kiln is hot.", "Can you remind me? Is the kiln hot?",
        ] {
            assert_eq!(wants_telling(words), None, "{words}");
        }
        for words in ["Sure, I can remind you tomorrow.", "Got it, I\u{2019}ll remind you.", "I'll let you know.", "I'll keep an eye on it.", "I will tell you when it's done.", "I'll keep track of the list for tomorrow.", "I'll keep that in mind.", "I will keep it in mind."] {
            assert!(promises_later(words), "{words}");
        }
        assert!(!promises_later("I can not remind you.") && !promises_later("Shall the lead remind you?"));
    }

    // danger: false-green: he hears "I'll let the lead know" and nothing goes out
    #[test]
    fn a_promise_to_tell_somebody_is_held_until_it_is_kept() {
        for words in ["I'll let the fleet lead know.", "I\u{2019}ll tell them now.", "Telling the lead now.", "I'll pass that on."] {
            assert!(claims_agent_asked(words), "{words}");
        }
        for words in ["I'll tell you when it's back.", "I'll let you know.", "All tests are passing now.", "You were asking what to pack for the mountains.", "What were you asking about?"] {
            assert!(!claims_agent_asked(words), "{words}");
        }
    }

    // danger: reached-people: his own assistant talks about him, or an agent is woken in his name for nothing
    #[test]
    fn words_of_the_model_to_itself_are_not_spoken_and_speech_like_them_is() {
        for (to_itself, speech) in [
            ("The owner is asking for more detail, but I need to clarify what \"that\" refers to.", "The owner of the repository is asking for more detail."),
            ("The owner wants the long version of what?", "You want the long version of what?"),
            ("The owner asked about the release.", "You asked about the release."),
            ("It seems the owner is referring to the release.", "It seems the release is on Friday."),
            ("The owner's asking for a recap.", "The owner's page is up again."),
            ("The owner is talking to somebody else.", "The owner field is empty in that file."),
            ("The user is asking about the release.", "The user table is back."),
            ("Okay, the user wants to know what landed.", "The user wants a refund, says the ticket."),
            ("He is asking for the long version.", "The fleet lead is asking for the long version."),
            ("He's referring to the last answer.", "He's done with the last check."),
            ("I need to clarify what he means.", "I need to know which one."),
            ("I need to clarify the request.", "I need to clarify that with the lead."),
            ("I should ask for clarification.", "I should have it in a minute."),
            ("I should respond briefly.", "I should say that the count is an hour old."),
            ("I must keep it short.", "I must have missed that."),
            ("I'm not sure what the owner means.", "I'm not sure what you mean."),
            ("Let me think.", "Let me look."),
            ("Let me think about what that refers to.", "Let me think about the lander."),
            ("My instructions say to be brief.", "The lead's instructions say Friday."),
            ("The question is ambiguous.", "The question is still out with the lead."),
        ] {
            assert!(is_self_talk(to_itself, false), "he hears: {to_itself}");
            assert!(!is_self_talk(speech, false), "he does not hear: {speech}");
        }
        assert!(!is_self_talk("He is asking for another hour.", true), "the lead, named before, is \"he\"");

        let mut parser = TalkStreamParser::new();
        let mut said = Vec::new();
        parser.push("The owner is asking for more detail, but I need to clarify what \"that\" refers to.\n@ask lead what is the status?\n", &mut said);
        parser.finish(&mut said);
        assert!(parser.unsure() && !said.iter().any(|e| matches!(e, StreamEvent::Sentence(_))), "{said:?}");
        assert!(asks_what_he_means("I'm not sure which second one you mean.") && !asks_what_he_means("The lead asks which build it was."));
    }

    // danger: lost-data: real spoken answers or @ask directives are swallowed by over-broad self-talk or uncertainty guards
    #[test]
    fn spoken_answers_and_lead_asks_are_not_swallowed_as_self_talk_or_unsure() {
        for speech in [
            "He's asking you to approve the release.",
            "The user is asking you for a refund.",
            "The owner is asking your team to check.",
            "The user is requesting a refund on ticket 42.",
            "I should answer that: three PRs landed today.",
            "I need to clarify that: the count only includes active lanes.",
            "It's not clear what that refers to in the deploy log.",
            "Let me think about that for a second.",
        ] {
            assert!(!is_self_talk(speech, false), "real speech swallowed: {speech}");
        }

        // Sentence-initial "Lead" sets somebody_named so a follow-up "He is ..." is kept.
        for pair in [
            "Lead is still checking. He is talking about the landing door.",
            "Lead is still checking. He is asking for another hour.",
        ] {
            let mut p = TalkStreamParser::new();
            let mut evs = Vec::new();
            p.push(pair, &mut evs);
            p.finish(&mut evs);
            let sents: Vec<_> = evs.iter().filter_map(|e| match e { StreamEvent::Sentence(s) => Some(s.as_str()), _ => None }).collect();
            assert_eq!(sents.len(), 2, "pair={pair} sents={sents:?}");
        }

        // Bug 2: uncertainty about code/commits does not count as asking what the owner means.
        assert!(!asks_what_he_means("I don't know which commit broke CI."));
        assert!(!asks_what_he_means("I'm not sure which PR caused the failure."));
        assert!(asks_what_he_means("I'm not sure which one you mean."));
        assert!(asks_what_he_means("I don't know which branch you want."));

        // Bug 3: confident self-talk mentioning "referring" or "means" must not set parser.unsure().
        for confident in [
            "The owner is referring to the deploy ticket.\n@ask lead what is the status?\n",
            "The owner means the Friday release.\n@ask lead is Friday still on track?\n",
        ] {
            let mut p = TalkStreamParser::new();
            let mut evs = Vec::new();
            p.push(confident, &mut evs);
            p.finish(&mut evs);
            assert!(p.saw_self_talk() && !p.unsure(), "confident self-talk marked unsure: {confident}");
            assert!(evs.iter().any(|e| matches!(e, StreamEvent::Directive(Directive::Ask(_)))), "{evs:?}");
        }
        let mut p = TalkStreamParser::new();
        let mut evs = Vec::new();
        p.push("I'm not sure what the owner means.\n@ask lead status?\n", &mut evs);
        p.finish(&mut evs);
        assert!(p.unsure());
    }

    // danger: stuck: a free place at the model is not given to the next in line, and his turn waits out its whole limit
    #[test]
    fn a_free_place_goes_to_the_next_in_line_at_once() {
        for _ in 0..40 {
            let gate = LlmGate::new();
            let first: Vec<_> = (1..=3).map(|n| gate.acquire(LlmPriority::OwnerTurn(n), Duration::from_secs(1)).unwrap()).collect();
            let next = Mutex::new(Vec::new());
            std::thread::scope(|scope| {
                for n in 4..=6 {
                    let (gate, next) = (&gate, &next);
                    scope.spawn(move || {
                        // Each keeps its place: one given back would wake the others.
                        let place = gate.acquire(LlmPriority::OwnerTurn(n), crate::testwait::HOLD);
                        next.lock().unwrap().push(place);
                    });
                }
                crate::testwait::until("three stand in line", || gate.state.lock().unwrap().waiters.len() == 3);
                drop(first);
                crate::testwait::until("each of the three has its place", || next.lock().unwrap().len() == 3);
            });
        }
    }

    #[test]
    fn llm_gate_prioritizes_newest_owner_turn_ahead_of_warm() {
        let gate = std::sync::Arc::new(LlmGate::new());
        let p1 = gate.acquire(LlmPriority::OwnerTurn(1), Duration::from_secs(1)).unwrap();
        let p2 = gate.acquire(LlmPriority::OwnerTurn(2), Duration::from_secs(1)).unwrap();
        let p3 = gate.acquire(LlmPriority::OwnerTurn(3), Duration::from_secs(1)).unwrap();
        assert!(gate.try_acquire().is_none(), "4th concurrent request must wait");
        drop((p1, p2, p3));
        assert!(gate.try_acquire().is_some());
    }
}
