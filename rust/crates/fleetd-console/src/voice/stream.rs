//! The way to the model: who may ask when, the streaming client, and answers tried while he is silent.

use super::heard::SaidNear;
use super::parser::{Directive, LookCmd, StreamEvent, TalkStreamParser};
use super::settings::FrontConfig;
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

/// Priority class for LLM calls on the voice line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LlmPriority {
    /// Owner's live spoken turn — newest sequence number goes first.
    OwnerTurn(u64),
    /// Returning look-up or follow-up summarization.
    LookupFollowup(u64),
    /// The search for an answer (`find`): behind everything that is spoken.
    Search(u64),
    /// 1-token prefix warm when a call opens (never delays a real turn).
    Warm,
}

impl LlmPriority {
    fn rank(self) -> (u8, u64) {
        match self {
            Self::OwnerTurn(seq) => (3, seq),
            Self::LookupFollowup(seq) => (2, seq),
            Self::Search(seq) => (1, seq),
            Self::Warm => (0, 0),
        }
    }
}

/// Every voice LLM request (turns, look-up follow-ups, warm) says that a person waits for it: RFC 9218's request header.
pub(crate) fn llm_request_target(cfg: &FrontConfig, _priority: LlmPriority) -> (String, Vec<(String, String)>) {
    (crate::voice::stream::chat_completions_url(&cfg.url), vec![("Priority".to_owned(), "u=0".to_owned())])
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
    /// Answers the model is asked for whose first sentence does not stand yet.
    unspoken: usize,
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

/// See [`LlmGate::writes`].
pub(crate) struct Writes<'a> {
    gate: &'a LlmGate,
    stands: bool,
}

impl Writes<'_> {
    pub(crate) fn first_stands(&mut self) {
        if !std::mem::replace(&mut self.stands, true) {
            let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            s.unspoken = s.unspoken.saturating_sub(1);
            self.gate.cv.notify_all();
        }
    }
}

impl Drop for Writes<'_> {
    fn drop(&mut self) {
        self.first_stands();
    }
}

impl LlmGate {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                in_flight: 0,
                unspoken: 0,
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

    /// The model writes an answer for him: until its first sentence stands, or it ends without one, no warm-up is sent.
    pub(crate) fn writes(&self) -> Writes<'_> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).unspoken += 1;
        Writes { gate: self, stands: false }
    }

    /// A warm-up's place: when no first sentence is awaited any more, a free one or none. Read by the model in the
    /// middle of that sentence, 700 new tokens held it up.
    pub(crate) fn acquire_behind(&self, limit: Duration) -> Option<LlmPermit<'_>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, waited) = self.cv.wait_timeout_while(state, limit, |s| s.unspoken > 0).unwrap_or_else(|e| e.into_inner());
        drop(state);
        if waited.timed_out() { None } else { self.try_acquire() }
    }

    /// A place, as soon as another one stays free after it; none after `limit`.
    pub(crate) fn acquire_sparing(&self, limit: Duration) -> Option<LlmPermit<'_>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let full = |s: &mut GateState| s.in_flight + 1 >= MAX_CONCURRENT_LLM || !s.waiters.is_empty();
        let (mut state, waited) = self.cv.wait_timeout_while(state, limit, full).unwrap_or_else(|e| e.into_inner());
        if waited.timed_out() {
            return None;
        }
        state.in_flight += 1;
        Some(LlmPermit { gate: self })
    }

    /// Try to acquire without waiting: a try of his words, and the quick judge of a cut sentence.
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

/// Normalize an OpenAI-compatible base URL into its `/v1/chat/completions` endpoint (matching ear.py).
pub(crate) fn chat_completions_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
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
    gate: &LlmGate,
    endpoint: &str,
    body: &Value,
    headers: &[(String, String)],
    first_timeout: Duration,
    total_timeout: Duration,
    mut on_delta: impl FnMut(&str) -> bool,
) -> StreamOutcome {
    stream_with_calls(gate, endpoint, body, headers, first_timeout, total_timeout, || true, |piece| matches!(piece, Piece::Words(delta) if on_delta(delta)))
}

/// What the model streams: words to speak, or a part of its calls of a tool (`delta.tool_calls`, as the server sent it).
pub(crate) enum Piece<'a> {
    Words(&'a str),
    Calls(&'a Value),
}

/// The same with the calls the model writes beside its words, given up as soon as `wanted` says no.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_with_calls(
    gate: &LlmGate,
    endpoint: &str,
    body: &Value,
    headers: &[(String, String)],
    first_timeout: Duration,
    total_timeout: Duration,
    wanted: impl Fn() -> bool,
    mut on_piece: impl FnMut(Piece<'_>) -> bool,
) -> StreamOutcome {
    let mut writes = gate.writes();
    stream_while(endpoint, body, headers, first_timeout, total_timeout, wanted, |piece| {
        let first = on_piece(piece);
        if first {
            writes.first_stands();
        }
        first
    })
}

/// The same, given up as soon as `wanted` says no: the connection closes and the model stops writing.
fn stream_while(
    endpoint: &str,
    body: &Value,
    headers: &[(String, String)],
    first_timeout: Duration,
    total_timeout: Duration,
    wanted: impl Fn() -> bool,
    mut on_piece: impl FnMut(Piece<'_>) -> bool,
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
            if give_pieces(&parsed, &mut on_piece).is_some() {
                return StreamOutcome::Complete;
            }
        }
        // Maybe it sent SSE without setting Content-Type: text/event-stream!
        let text = String::from_utf8_lossy(&raw);
        let mut any = false;
        for line in text.lines() {
            if let Some(data) = parse_sse_line(line) {
                any |= give_pieces(&data, &mut on_piece).is_some();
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
                if let Ok(data) = serde_json::from_str(trimmed) {
                    *had_first |= give_pieces(&data, &mut on_piece) == Some(true);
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
        if let Some(data) = parse_sse_line(sse_buf.trim()) {
            had_first |= give_pieces(&data, &mut on_piece) == Some(true);
        } else if let Ok(parsed) = serde_json::from_str::<Value>(sse_buf.trim()) {
            if let Some(first) = give_pieces(&parsed, &mut on_piece) {
                had_first |= first;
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
/// writes and nothing else: no row, no directive carried out, nothing said, until his turn asks the same question
/// ([`question_of`](super::prompt::question_of)) and takes the text over. Tries carry rising numbers: a newer one, or a turn with another question, overtakes the one before it.
#[derive(Default)]
pub(crate) struct Tries {
    slot: Mutex<(u64, Option<Arc<Try>>)>,
}

pub(crate) struct Try {
    question: String,
    text: Mutex<TryText>,
    grew: Condvar,
    /// Asked with it, for the turn that takes the try over.
    pub(crate) near: Mutex<Option<SaidNear>>,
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
        slot.1 = question.map(|question| Arc::new(Try { question, text: Mutex::default(), grew: Condvar::new(), near: Mutex::default() }));
        slot.1.clone()
    }

    /// The number of the newest try.
    pub(crate) fn newest(&self) -> u64 {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    /// Whether a try newer than `no` waits for its turn.
    pub(crate) fn waits_after(&self, no: u64) -> bool {
        let slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.0 > no && slot.1.is_some()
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
    /// `on_looks`: her look-ups so far, each time one more line of them stands.
    pub(crate) fn run(
        &self, gate: &LlmGate, target: (String, Vec<(String, String)>), body: &Value, first: Duration, total: Duration, mut on_looks: impl FnMut(&[LookCmd]),
    ) {
        // His own turns go first: a try takes a free place or none.
        let outcome = match gate.try_acquire() {
            None => StreamOutcome::FailedBeforeFirstSentence("voice line busy".into()),
            Some(_permit) => {
                let (mut writes, mut parser, mut events) = (gate.writes(), TalkStreamParser::new(), Vec::new());
                let (mut looks, mut read) = (Vec::new(), 0);
                let mut stands = |events: &[StreamEvent]| {
                    let had = looks.len();
                    looks.extend(events[read..].iter().filter_map(|event| match event {
                        StreamEvent::Directive(Directive::Look(cmd)) => Some(cmd.clone()),
                        _ => None,
                    }));
                    read = events.len();
                    if looks.len() > had {
                        on_looks(&looks);
                    }
                };
                let outcome = stream_while(&target.0, body, &target.1, first, total, || !self.text().overtaken, |piece| {
                    let Piece::Words(delta) = piece else { return false };
                    self.text().deltas.push(delta.to_owned());
                    self.grew.notify_all();
                    parser.push(delta, &mut events);
                    if !events.is_empty() || parser.opening().is_some() {
                        writes.first_stands();
                    }
                    stands(&events);
                    true
                });
                // Her last line has no end of its own.
                parser.finish(&mut events);
                stands(&events);
                outcome
            }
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

    /// The first sentence the model writes, as soon as it is whole or its part up to a comma, which is spoken by itself, stands;
    /// none when it is overtaken, fails or writes only directives.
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
            let said = said.or_else(|| parser.opening().map(str::to_owned));
            if said.is_some() || ended {
                return said;
            }
        }
    }
}

fn parse_sse_line(line: &str) -> Option<Value> {
    serde_json::from_str(line.strip_prefix("data:")?.trim()).ok()
}

/// The words and the calls of one event, or of a whole answer, given on. None: it holds neither.
/// -> whether a first sentence stands, or a call has begun.
fn give_pieces(data: &Value, on_piece: &mut impl FnMut(Piece<'_>) -> bool) -> Option<bool> {
    let choice = data.pointer("/choices/0")?;
    let part = |name: &str| ["delta", "message"].iter().find_map(|of| choice.get(of)?.get(name)).filter(|v| !v.is_null());
    let words = part("content").and_then(Value::as_str);
    let calls = part("tool_calls").filter(|calls| calls.as_array().is_some_and(|calls| !calls.is_empty()));
    let mut first = false;
    if let Some(words) = words.filter(|words| !words.is_empty()) {
        first |= on_piece(Piece::Words(words));
    }
    if let Some(calls) = calls {
        first |= on_piece(Piece::Calls(calls));
    }
    (words.is_some() || calls.is_some()).then_some(first)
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
    fn chat_completions_url_normalizes_base_v1_and_full_paths() {
        assert_eq!(chat_completions_url("http://ear-host:8082"), "http://ear-host:8082/v1/chat/completions");
        assert_eq!(chat_completions_url("http://ear-host:8082/v1/"), "http://ear-host:8082/v1/chat/completions");
        assert_eq!(
            chat_completions_url("http://ear-host:8082/v1/chat/completions"),
            "http://ear-host:8082/v1/chat/completions"
        );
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
        drop(p1);
        assert!(gate.acquire_sparing(Duration::ZERO).is_none(), "the last place is kept for his own next words");
        std::thread::scope(|s| {
            let waits = s.spawn(|| gate.acquire_sparing(crate::testwait::HOLD).is_some());
            drop(p2);
            assert!(waits.join().unwrap(), "it was not asked once a place came free");
        });
        drop(p3);
        assert!(gate.try_acquire().is_some());
        let mut writes = gate.writes();
        assert!(gate.acquire_behind(Duration::ZERO).is_none(), "a warm-up is read before the first sentence stands");
        writes.first_stands();
        assert!(gate.acquire_behind(Duration::ZERO).is_some(), "the rest of the answer holds no warm-up up");
    }
}
