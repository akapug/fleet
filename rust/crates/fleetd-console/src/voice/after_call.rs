//! What the lead is given: a question of his that nobody answered, and after a call what of it was passed to nobody.

use super::answers::emit_returning_answer;
use super::call_record::{CallItem, CallRecord, CallTurn, HeardState, ItemState, OpenQuestion, TurnSource};
use super::call_sheet::CallSheetStore;
use super::front::{gate_of, CallGates, FrontRuntime};
use super::her_words::promises_lookup_or_check;
use super::his_words::{begins_with, is_hold_phrase, is_pure_small_talk, is_question, is_question_change_or_drop};
use super::look_rounds::STILL_LOOKING;
use super::outgoing::{require_forward_room, resolve_lead, HisWords};
use super::restart::{watch_question, ResumePaths, RESTARTED_NOTICE};
use super::say::PLAIN_FAILURE_LINE;
use super::settings::FrontConfig;
use super::text::{clip_chars, single_line};
use fleetd_chat::post::{dm as chat_dm, PostOptions};
use fleetd_chat::store::{ChatStore, PostGate};
use fleetd_infra::time::Zone;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long after his last word he has the answer to it, or the lead gets the question.
const ANSWER_DUE_MS: u64 = 45_000;
/// How often the server looks for that, and for a call that is over, to give the lead what of it was passed to nobody.
pub(super) const AFTER_CALL_EVERY: Duration = Duration::from_secs(2);
/// The most of one line of his, and of the answer to it, in that message.
const AFTER_CALL_HIS_CHARS: usize = 600;
const AFTER_CALL_ANSWER_CHARS: usize = 80;

pub(super) fn tell_lead_after_call(store: &ChatStore, cfg: &FrontConfig, call: &Mutex<CallSheetStore>, gates: &Arc<OnceLock<CallGates>>) {
    if !cfg.enabled() {
        return;
    }
    let Ok(room) = require_forward_room(store, &cfg.room) else { return };
    let Some(lead) = resolve_lead(store, cfg, &room) else { return };
    // The page hangs up by itself; a minute more than it can take, and no close will come. Never by itself: the call is
    // over when the next words would open a new one.
    /// Minutes a voice call stays open after quiet; formerly `console.voice_quiet_end_min`.
    const VOICE_QUIET_END_MIN: u64 = 3;
    let quiet_ms = (fleetd_infra::oncall::unclosed_min(Some(VOICE_QUIET_END_MIN)).min(240) + 1) * 60_000;
    let mut calls = call.lock().unwrap_or_else(|e| e.into_inner()).take_call_over(crate::voice::call_record::now_epoch_ms(), quiet_ms);
    // Before the start has bound the windows nobody can say whether a call by phone may be told: the next look takes it.
    if gates.get().is_none() && calls.iter().any(|c| !c.by_call.is_empty()) {
        return call.lock().unwrap_or_else(|e| e.into_inner()).give_call_back(&calls);
    }
    // What he said by a phone whose window is over is told to nobody.
    let mut standing = HashMap::new();
    for window in calls.iter().flat_map(|c| c.by_call.values()) {
        if !standing.contains_key(window) {
            standing.insert(window.clone(), gate_of(gates, Some(window)).filter(PostGate::open));
        }
    }
    for c in &mut calls {
        let mut told = true;
        c.turns.retain(|t| {
            if t.role == "user" {
                told = c.by_call.get(&t.row_id).map_or(t.via != TurnSource::Phone, |window| standing[window].is_some());
            }
            told
        });
    }
    let lines = passed_to_nobody(&calls);
    if lines.is_empty() {
        return;
    }
    // Of a call by phone it is the voice's own row, on none of his rails.
    let by_phone = calls.iter().flat_map(|c| &c.turns).any(|t| t.via == TurnSource::Phone);
    let origin = if by_phone { TurnSource::Phone } else { TurnSource::Page }.seat_origin();
    let text = format!(
        "[FYI] voice-front, on the line with the owner. The call is over. This he told to the voice alone: no agent has it, and he waits for no answer to it (not orders of his).\n{}",
        lines.join("\n")
    );
    let opts = PostOptions { origin: Some(origin.into()), ..Default::default() };
    // One that ends meanwhile holds this back: the next look tells the rest without it.
    let gates: Vec<PostGate> = standing.into_values().flatten().collect();
    let store = &store.clone().with_gate((!gates.is_empty()).then(|| PostGate::new(move || gates.iter().all(PostGate::open))));
    if let Err(e) = chat_dm(store, &lead, &cfg.seat, &text, &opts) {
        call.lock().unwrap_or_else(|e| e.into_inner()).give_call_back(&calls);
        eprintln!("fleetd-console: voice-front could not give the lead what of a call went to nobody: {e}");
    }
}

/// What became of a line of his.
enum Fate {
    /// An agent has it, it was answered, or there is nothing in it for anybody.
    Settled,
    /// The answer may still come.
    Waits,
    /// He asked and has no answer: what failed.
    Unanswered(String),
    /// He told it to the voice alone, or cut the looked-up answer off.
    Alone,
}

/// The fate of `turn` by the sheets. `turn_over`: this server says no more to it.
fn fate_of(calls: &[CallRecord], turn: &CallTurn, turn_over: bool, now_ms: u64) -> Fate {
    let norm = crate::voice::text::normalize_sentence(&turn.text);
    let id = turn.row_id.as_str();
    let mut later = calls.iter().flat_map(|c| &c.turns).skip_while(|t| !std::ptr::eq(*t, turn)).skip(1).filter(|t| t.role == "user" && t.via == turn.via && !t.not_to_her());
    let next = later.clone().next();
    let spoke_on = next.is_some();
    let dropped = next.is_some_and(|t| is_question_change_or_drop(&t.text));
    // Half a sentence stands again at the start of the whole one.
    let said_again = later.any(|t| crate::voice::text::normalize_sentence(&t.text).starts_with(&norm));
    let looks: Vec<_> = calls.iter().flat_map(|c| &c.items).filter(|i| i.turn_id == id).collect();
    if id.is_empty() || said_again || dropped || looks.iter().any(|i| i.row_id.is_some() || i.state == ItemState::Changed) || calls.iter().any(|c| c.quiet_turns.iter().any(|q| q == id)) || never_an_ask(&turn.text, &norm) {
        return Fate::Settled;
    }
    let said: Vec<_> = calls.iter().flat_map(|c| &c.turns).filter(|t| t.role == "assistant" && (t.turn_id == id || t.answers == id)).collect();
    if looks.is_empty() && !asks_something(&turn.text, &norm) && !said.iter().any(|t| promises_lookup_or_check(&t.text)) {
        return Fate::Alone;
    }
    let found = |i: &CallItem| i.state == ItemState::Told && !i.result.as_deref().is_some_and(|r| r.starts_with(crate::voice::lookups::READY));
    if looks.iter().any(|i| found(i)) {
        let mut told = said.iter().filter(|t| t.answers == id).peekable();
        return if told.peek().is_some() && told.all(|t| t.heard == HeardState::Unheard) { Fate::Alone } else { Fate::Settled };
    }
    // That it found nothing is said in the look-up's own sentence: anything else of hers is an answer from what she knows.
    let nothing: Vec<String> = looks.iter().filter_map(|i| i.result.as_deref()).map(|r| crate::voice::text::normalize_sentence(r.trim_start_matches(crate::voice::lookups::READY))).collect();
    let answered = said.iter().filter(|t| looks.is_empty() || t.answers == id).any(|t| {
        let words = crate::voice::text::normalize_sentence(&t.text);
        !says_no_answer(&t.text) && !nothing.iter().any(|n| words.contains(n.as_str()))
    });
    // Her own search found nothing and she offered to ask: whether somebody is asked is his to say, so nobody is woken.
    if !answered && looks.iter().any(|i| i.what.starts_with("looked find ")) {
        let searching = looks.iter().any(|i| i.state == ItemState::Out) && !calls.iter().any(|c| c.ended && c.turns.iter().any(|t| std::ptr::eq(t, turn)));
        return if searching { Fate::Waits } else { Fate::Alone };
    }
    let asked_again = said.iter().any(|t| t.text == PLAIN_FAILURE_LINE || t.text == RESTARTED_NOTICE);
    // He cut into it and said something else.
    let cut = looks.is_empty() && said.last().is_some_and(|t| t.heard == HeardState::Unheard);
    if answered || ((asked_again || cut) && spoke_on) {
        return Fate::Settled;
    }
    let ended = calls.iter().any(|c| c.ended && c.turns.iter().any(|t| std::ptr::eq(t, turn)));
    let out = looks.iter().any(|i| matches!(i.state, ItemState::Out | ItemState::Back));
    let failed = looks.iter().find(|i| i.state != ItemState::Out).map(|i| {
        let result = i.result.as_deref().unwrap_or("no result");
        format!("I {}, and got: {}", i.what, clip_chars(result.trim_start_matches(crate::voice::lookups::READY), AFTER_CALL_ANSWER_CHARS))
    });
    let late = now_ms.saturating_sub(turn.at_ms) >= ANSWER_DUE_MS;
    match failed {
        Some(failed) if !out && (turn_over || ended || late) => Fate::Unanswered(failed),
        _ if late => Fate::Unanswered(format!("no answer came within {} seconds", ANSWER_DUE_MS / 1000)),
        _ if ended => Fate::Unanswered("he hung up before an answer came".to_owned()),
        None if turn_over && !asked_again => Fate::Unanswered("I had nothing to look it up with".to_owned()),
        _ => Fate::Waits,
    }
}

/// Small talk, "stop", a number of the sheet, or a few words that ask nothing.
fn never_an_ask(text: &str, norm: &str) -> bool {
    const COUNTS: &[&str] = &["number", "item", "the", "and", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "first", "second", "third", "last"];
    (norm.split(' ').count() <= 3 && !text.contains('?'))
        || is_pure_small_talk(text)
        || is_hold_phrase(text)
        || norm.split(' ').all(|w| COUNTS.contains(&w) || w.chars().all(|c| c.is_ascii_digit()))
}

/// Whether he wants an answer, asked for as a question or as a request.
fn asks_something(text: &str, norm: &str) -> bool {
    begins_with(norm, &["can you", "could you", "tell me", "give me", "show me", "read me"]) || is_question(text)
}

/// Nothing in these words of hers is an answer: a promise, "One moment.", or that she could not.
pub(super) fn says_no_answer(said: &str) -> bool {
    said == PLAIN_FAILURE_LINE
        || said == RESTARTED_NOTICE
        || crate::voice::text::split_sentences_for_dedup(said).iter().all(|s| {
            let norm = crate::voice::text::normalize_sentence(s);
            promises_lookup_or_check(s) || norm == "one moment" || s == STILL_LOOKING || ["i could not ", "i couldnt ", "i found no", "i did not send "].iter().any(|start| norm.starts_with(start))
        })
}

/// While the call runs, or as it ends: a question of his that nobody answers goes to the lead at once, in a private row that
/// wakes it, and the answer to that row is read to him.
pub(super) fn pass_on_unanswered(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, at: &ResumePaths) {
    if !cfg.enabled() {
        return;
    }
    let sheet = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let (calls, over) = sheet().untold();
    let mut said = false;
    for (rec, turn) in calls.iter().flat_map(|c| c.turns.iter().filter(|t| t.role == "user").map(move |t| (c, t))) {
        // While the call runs the one loop has each turn, and ends it with an answer of its own unless he speaks over it. Only what
        // he asked last, before he hung up, has nobody.
        if cfg.one_loop && !(rec.ended && rec.turns.iter().rfind(|t| t.role == "user").is_some_and(|last| last.row_id == turn.row_id)) {
            continue;
        }
        let Fate::Unanswered(failed) = fate_of(&calls, turn, over.contains(&turn.row_id), crate::voice::call_record::now_epoch_ms()) else { continue };
        // By phone only while its window stands, as after the call.
        let window = rec.by_call.get(&turn.row_id);
        let gate = gate_of(&rt.calls, window);
        if gate.as_ref().map_or(turn.via == TurnSource::Phone, |gate| !gate.open()) {
            continue;
        }
        let Some(lead) = require_forward_room(store, &cfg.room).ok().and_then(|room| resolve_lead(store, cfg, &room)) else { return };
        let claimed = sheet().claim_line(&rec.id, &turn.row_id);
        if let Err(e) = claimed {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                eprintln!("fleetd-console: voice-front could not mark a question for the lead: {e}");
            }
            continue;
        }
        let store = &store.clone().with_gate(gate);
        let text = format!(
            "@{lead} [ACT] voice-front, on the line with the owner. He asked the voice this and has no answer (a question, not orders of his). Reply to this row: your words are read to him.\n{}. What failed: {failed}",
            line_of_his(&calls, turn, "said")
        );
        let opts = PostOptions { origin: Some(turn.via.seat_origin().into()), ..Default::default() };
        let (room, row_id) = match chat_dm(store, &lead, &cfg.seat, &text, &opts) {
            Ok((room, row)) => (room, row.id.unwrap_or_default()),
            Err(e) => {
                sheet().give_line_back(&rec.id, &turn.row_id);
                eprintln!("fleetd-console: voice-front could not give the lead a question nobody answered: {e}");
                continue;
            }
        };
        if !sheet().holds(&turn.row_id) {
            continue;
        }
        let item = sheet().add_item(&turn.text, &format!("asked {lead}"), "", &turn.row_id, Some(row_id.clone()));
        sheet().finish_item(item, ItemState::Out, None, &room);
        if !rec.ended && !std::mem::replace(&mut said, true) {
            emit_returning_answer(store, cfg, rt, &turn.row_id, "I passed that on to the lead.");
        }
        let q = OpenQuestion { item, line_seat: None, row_id, about: clip_chars(&turn.text, AFTER_CALL_ANSWER_CHARS), window: window.cloned(), room: Some(room) };
        watch_question(at, rt, cfg, "", "", "", q);
    }
}

/// His lines of these sheets that he told to the voice alone.
fn passed_to_nobody(calls: &[CallRecord]) -> Vec<String> {
    let his = calls.iter().flat_map(|c| &c.turns).filter(|t| t.role == "user");
    his.filter(|t| matches!(fate_of(calls, t, true, u64::MAX), Fate::Alone)).map(|t| format!("- {}", line_of_his(calls, t, "answered"))).collect()
}

/// A line of his with its Pacific time and the start of what the voice said to it.
fn line_of_his(calls: &[CallRecord], turn: &CallTurn, verb: &str) -> String {
    let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap_or_else(|_| Zone::local());
    let plain = |text: &str, max: usize| clip_chars(&single_line(&text.replace('@', "")), max);
    let said: Vec<&CallTurn> = calls.iter().flat_map(|c| &c.turns).filter(|t| t.role == "assistant" && (t.turn_id == turn.row_id || t.answers == turn.row_id)).collect();
    let answer = plain(&said.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join(" "), AFTER_CALL_ANSWER_CHARS);
    let cut = match said.last().filter(|t| t.heard == HeardState::Unheard) {
        Some(t) if t.hung_up => " (he hung up before he heard it)",
        Some(_) => " (he cut it off)",
        None => "",
    };
    let his = HisWords { now: plain(&turn.text, AFTER_CALL_HIS_CHARS), before: Vec::new(), fault: None, asked_back: None, beside: None, adds_to: None, via: turn.via, line: None, back: false, to: None };
    let answered = if answer.is_empty() { "I said nothing to it".to_owned() } else { format!("I {verb}: {answer}{cut}") };
    format!("{} PT {}. {answered}", zone.clock_12h((turn.at_ms / 1000) as i64), his.quoted())
}
