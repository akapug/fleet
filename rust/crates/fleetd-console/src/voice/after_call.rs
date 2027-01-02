//! What the lead is given after a call: what of it was passed to nobody.

use super::call_record::{CallRecord, CallTurn, HeardState, TurnSource};
use super::call_sheet::Sheet;
use super::front::{gate_of, CallGates};
use super::heard::{is_hold_phrase, is_pure_small_talk};
use super::outgoing::{require_forward_room, resolve_lead};
use super::settings::FrontConfig;
use super::text::{clip_chars, normalize_sentence, single_line};
use fleetd_chat::post::{dm as chat_dm, PostOptions};
use fleetd_chat::store::{ChatStore, PostGate};
use fleetd_infra::time::Zone;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How often the server looks for a call that is over.
pub(super) const AFTER_CALL_EVERY: Duration = Duration::from_secs(2);
/// The most of one line of his, and of the answer to it, in that message.
const AFTER_CALL_HIS_CHARS: usize = 600;
const AFTER_CALL_ANSWER_CHARS: usize = 80;
/// So few words of his hold nothing for an agent.
const FEW_WORDS: usize = 3;

pub(super) fn tell_lead_after_call(store: &ChatStore, cfg: &FrontConfig, call: &Sheet, gates: &Arc<OnceLock<CallGates>>) {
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

/// Whether these words of his went to no agent, and nothing was run for them: he told her something, and she only talked.
fn told_to_her_alone(calls: &[CallRecord], turn: &CallTurn) -> bool {
    let norm = normalize_sentence(&turn.text);
    // Half a sentence stands again at the start of the whole one.
    let mut later = calls.iter().flat_map(|c| &c.turns).skip_while(|t| !std::ptr::eq(*t, turn)).skip(1).filter(|t| t.role == "user" && t.via == turn.via);
    let went = calls.iter().any(|c| c.items.iter().any(|i| i.turn_id == turn.row_id) || c.quiet_turns.contains(&turn.row_id));
    !turn.row_id.is_empty() && !turn.looked && !went && !turn.text.contains('?') && norm.split(' ').count() > FEW_WORDS
        && !is_pure_small_talk(&turn.text) && !is_hold_phrase(&turn.text) && !later.any(|t| normalize_sentence(&t.text).starts_with(&norm))
}

/// His lines of these sheets that he told to the voice alone.
fn passed_to_nobody(calls: &[CallRecord]) -> Vec<String> {
    let his = calls.iter().flat_map(|c| &c.turns).filter(|t| t.role == "user");
    his.filter(|t| told_to_her_alone(calls, t)).map(|t| format!("- {}", line_of_his(calls, t))).collect()
}

pub(super) fn pacific_clock(ms: u64) -> String {
    Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap_or_else(|_| Zone::local()).clock_12h((ms / 1000) as i64)
}

/// A line of his with its Pacific time and the start of what the voice said to it.
fn line_of_his(calls: &[CallRecord], turn: &CallTurn) -> String {
    let plain = |text: &str, max: usize| clip_chars(&single_line(&text.replace('@', "")), max);
    let said: Vec<&CallTurn> = calls.iter().flat_map(|c| &c.turns).filter(|t| t.role == "assistant" && (t.turn_id == turn.row_id || t.answers == turn.row_id)).collect();
    let answer = plain(&said.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join(" "), AFTER_CALL_ANSWER_CHARS);
    let cut = match said.last().filter(|t| t.heard == HeardState::Unheard) {
        Some(t) if t.hung_up => " (he hung up before he heard it)",
        Some(_) => " (he cut it off)",
        None => "",
    };
    let answered = if answer.is_empty() { "I said nothing to it".to_owned() } else { format!("I answered: {answer}{cut}") };
    format!("{} PT {}: \"{}\". {answered}", pacific_clock(turn.at_ms), turn.via.he_said(), plain(&turn.text, AFTER_CALL_HIS_CHARS))
}
