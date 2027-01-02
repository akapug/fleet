//! The way to the model: who may ask when, what a request holds, and the streaming client.

use super::settings::FrontConfig;
use fleetd_infra::http::{post_stream, Next};
use fleetd_infra::time::Deadline;
use serde_json::{json, Value};
use std::collections::BinaryHeap;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Max concurrent LLM calls on the voice line (Contract §2b: 4 chats at once -> at most 3 asks).
const MAX_CONCURRENT_LLM: usize = 3;

/// Priority class for LLM calls on the voice line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LlmPriority {
    /// Owner's live spoken turn — newest sequence number goes first.
    OwnerTurn(u64),
    /// An agent's answer that is put into words.
    Reply,
}

impl LlmPriority {
    fn rank(self) -> (u8, u64) {
        match self {
            Self::OwnerTurn(seq) => (2, seq),
            Self::Reply => (1, 0),
        }
    }
}

/// Every voice LLM request says that a person waits for it: RFC 9218's request header.
pub(crate) fn llm_request_target(cfg: &FrontConfig) -> (String, Vec<(String, String)>) {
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

    /// Try to acquire without waiting.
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

/// What the model streams: words to speak, or a part of its calls of a tool (`delta.tool_calls`, as the server sent it).
pub(crate) enum Piece<'a> {
    Words(&'a str),
    Calls(&'a Value),
}

/// Stream an OpenAI-compatible `/v1/chat/completions` request: its words and its calls as they come, each given to `give`, which says
/// whether a first sentence stands. Until one does `first` holds, then `whole`. Given up as soon as `wanted` says no: the connection
/// closes and the model stops writing. `Err`: why it is not a whole answer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_chat(
    gate: &LlmGate,
    endpoint: &str,
    body: &Value,
    headers: &[(String, String)],
    first: Duration,
    whole: Duration,
    wanted: impl Fn() -> bool,
    mut give: impl FnMut(Piece<'_>) -> bool,
) -> Result<(), String> {
    let (mut writes, mut line, mut no_event) = (gate.writes(), Vec::new(), Vec::new());
    let (mut began, mut done) = (false, false);
    let ended = post_stream(endpoint, &body.to_string(), headers, first, whole, &wanted, &mut |piece| {
        for &byte in piece {
            line.push(byte);
            if byte != b'\n' {
                continue;
            }
            let data = line.strip_prefix(b"data:").map(<[u8]>::trim_ascii);
            done |= data == Some(b"[DONE]");
            match data.map(serde_json::from_slice) {
                Some(Ok(event)) => began |= give_pieces(&event, &mut give) == Some(true),
                Some(Err(_)) => {}
                None => no_event.extend_from_slice(&line),
            }
            line.clear();
        }
        if began {
            writes.first_stands();
        }
        if done { Next::Enough } else if began { Next::More } else { Next::First }
    })
    .map_err(|e| e.to_string())?;
    // A server that does not stream sends the answer in one.
    no_event.extend(line);
    let mut in_one = || serde_json::from_slice(&no_event).is_ok_and(|answer| give_pieces(&answer, &mut give).is_some());
    (done || in_one() || ended && (began || no_event.trim_ascii().is_empty())).then_some(()).ok_or_else(|| "it broke off".to_owned())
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

/// What every request to the model holds: no thinking, and the same answer to the same words.
pub(super) fn chat_body(model: &str, max_tokens: usize, messages: Vec<Value>) -> Value {
    json!({
        "model": model,
        "temperature": 0,
        "max_tokens": max_tokens,
        "enable_thinking": false,
        "reasoning_effort": "none",
        "thinking_token_budget": 0,
        "chat_template_kwargs": {"enable_thinking": false},
        "messages": messages,
    })
}

/// One word of the quick model to `words` by `rule`; None: none came in time.
pub(super) fn one_word(rule: &str, words: &str, cfg: &FrontConfig) -> Option<String> {
    let (endpoint, headers) = llm_request_target(cfg);
    let body = chat_body(&cfg.model, 2, vec![json!({"role": "system", "content": rule}), json!({"role": "user", "content": words})]);
    let reply = fleetd_infra::http::post_reply(&endpoint, &body.to_string(), &headers, Duration::from_secs(1)).ok()?;
    let said: Value = serde_json::from_slice(&reply.body).ok()?;
    Some(said.pointer("/choices/0/message/content")?.as_str()?.trim().to_ascii_lowercase())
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

    // danger: reached-people: a free place at the model is not given to the next in line, and his turn waits out its whole limit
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
