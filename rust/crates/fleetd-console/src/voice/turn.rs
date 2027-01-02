//! One turn of his, from his words to the last row about it.

use super::answers::release_held_answers;
use super::call_record::TurnSource;
use super::front::FrontRuntime;
use super::heard::{asks_for_the_unheard, is_halt, is_hold_phrase, let_wait, maybe_join_cut_sentence, says_it_was_for_her, take_overheard, HisTurn, SaidNear, TELL_WHOM};
use super::his_words::code_answers;
use super::line::{ends_the_half, straight_line};
use super::names::receivers;
use super::one_loop;
use super::outgoing::Giving;
use super::say::{append_triage_ledger, say_without_model};
use super::settings::FrontConfig;
use super::tone::Tone;
use fleetd_chat::store::ChatStore;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// His words of one turn, and what is at hand to answer them.
#[derive(Clone, Copy)]
pub(super) struct Turn<'a> {
    pub store: &'a ChatStore,
    pub owner_name: &'a str,
    pub cfg: &'a FrontConfig,
    pub rt: &'a FrontRuntime,
    pub his: &'a HisTurn,
    pub words: &'a str,
    pub started: Instant,
}

impl Turn<'_> {
    /// An answer that no model is asked for.
    pub(super) fn say(&self, said: &str, why: &str) {
        say_without_model(self.store, self.cfg, self.rt, self.his, self.started, self.words, said, why);
    }
}

/// One turn of his, from his words to the last row about it.
pub(super) fn run_talk_turn(store: &ChatStore, owner_name: &str, utterance: &str, his: &HisTurn, cfg: &FrontConfig, rt: &FrontRuntime) {
    let started = Instant::now();
    let sheet = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
    // A card read on an earlier turn that she never said aloud is no yes's to rule.
    sheet().drop_card_read_staged();
    let mut waited = take_overheard(&rt.overheard, |call, _| call == &his.call && says_it_was_for_her(utterance, &cfg.seat));
    // The last words were for her: they are his turn, and what he says now has no answer of its own.
    let brought = waited.pop().and_then(|mut last| {
        last.heard.take()?.keep();
        his.said_to_her();
        sheet().mark_turn_quiet(&his.ask_id);
        Some((HisTurn { ask_id: std::mem::take(&mut last.row), heard: None, ..his.clone() }, std::mem::take(&mut last.words)))
    });
    let his = brought.as_ref().map_or(his, |(his, _)| his);
    // "Grinch on" is a whole sentence of his, though it ends like half of one.
    let tone = Tone::asked_for(utterance);
    let mut ahead = None;
    let joined = match &brought {
        Some((_, words)) => Some(words.clone()),
        None if tone.is_some() || is_hold_phrase(utterance) || ends_the_half(store, utterance, his, cfg, rt) => Some(utterance.trim().to_owned()),
        None => maybe_join_cut_sentence(store, utterance, his, cfg, rt, started, &mut ahead),
    };
    let Some(words) = joined else { return };
    // He has gone on: the words before these were not for her.
    drop(take_overheard(&rt.overheard, |call, _| call == &his.call));
    let turn = Turn { store, owner_name, cfg, rt, his, words: &words, started };
    // Whatever she is saying ends with his next words.
    let my_seq = rt.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
    if is_hold_phrase(&words) {
        sheet().record_owner_turn(&his.ask_id, &words, his.via);
        rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner()).0 = true;
        return stay_quiet(&turn, None, "quiet: hold on");
    }
    let missed = {
        let mut call = sheet();
        call.go_on();
        call.unheard_answer()
    };
    if !missed.is_empty() && asks_for_the_unheard(&words, &receivers(store, &rt.names.get(store, &cfg.lead))) {
        turn.say(&missed, "what he hung up on");
        return release_held_answers(store, cfg, rt);
    }
    release_held_answers(store, cfg, rt);
    if let Some(tone) = tone {
        // It is kept for the page too, so a call does not set it.
        if his.via == TurnSource::Phone {
            return turn.say("My tone is set on the page, not by phone.", "tone asked by phone");
        }
        let kept = tone.keep(&store.global_dir);
        if let Err(e) = &kept {
            eprintln!("fleetd-console: voice tone not kept: {e}");
        }
        return turn.say(if kept.is_ok() { tone.confirms() } else { "I could not keep that." }, "tone set by his word");
    }
    let call_stands = his.call.window.as_ref().is_some_and(|window| rt.calls.get().is_some_and(|gates| gates(window).open()));
    if cfg.card_yes && his.via == TurnSource::Phone && call_stands && plain_yes(&words) {
        let pending = sheet().card_read(&his.call).map(|read| (read.id.clone(), read.rev));
        if let Some((id, rev)) = pending {
            if let Some(cards) = rt.lookups.cards.clone() {
                let call = if his.call.name.is_empty() { his.call.window.clone().unwrap_or_default() } else { his.call.name.clone() };
                let said = match cards.read(&id) {
                    Ok(card) if card.rev == rev => cards.rule(&id, rev, &call),
                    Ok(_) => Err("That card changed since I read it to you.".to_owned()),
                    Err(why) => Err(why),
                };
                return turn.say(&said.unwrap_or_else(|why| why), "yes on the card read aloud");
            }
        }
    }
    let Some(words) = straight_line(&turn) else { return };
    let turn = Turn { words: &words, ..turn };
    let dropped = {
        let mut call = sheet();
        let dropped = call.close_out_for_change(&words);
        call.record_owner_turn(&his.ask_id, &words, his.via);
        dropped
    };
    if is_halt(&words) {
        return stay_quiet(&turn, dropped, "quiet: stop");
    }
    // The model is asked beside what the code still has to find out; where the code answers alone it is not.
    if ahead.is_none() && !code_answers(&words, &receivers(store, &rt.names.get(store, &cfg.lead))) {
        ahead = Some(one_loop::FirstAsk::of(&turn));
    }
    let giving = Giving::of(&turn);
    if giving.tells_nobody() {
        return turn.say(TELL_WHOM, "nobody was named");
    }
    // Words that he brought back himself, or typed, are to her.
    let near = || (his.heard.is_some() && !giving.said_to_her()).then(|| SaidNear::ask(&rt.gate, cfg, &words, None));
    if giving.of_what_went() && near().is_some_and(SaidNear::holds) {
        return stay_quiet(&turn, dropped, "quiet: not said to her");
    }
    if giving.by_code() {
        return;
    }
    let near = near();
    if !one_loop::answer(&turn, &giving, my_seq, near, ahead) {
        stay_quiet(&turn, dropped, "quiet: not said to her");
    }
}

/// Whether `words` is a plain yes and nothing more: after filler lead-ins ("um", "so"), every word is an explicit
/// assent — yes, yeah, yep — or a trailing "please" or "thanks". "Ok" and "sure" are left out: said to somebody else
/// they are not a ruling. Anything else is his next sentence, not a yes.
fn plain_yes(words: &str) -> bool {
    const YES: &[&str] = &["yes", "yeah", "yep", "yup"];
    const FILLER: &[&str] = &["um", "uh", "well", "so", "and", "like", "just", "now", "then"];
    const POLITE: &[&str] = &["please", "thanks", "thank", "you"];
    let mut tokens: Vec<String> = words
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';', ':'])
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    while tokens.first().is_some_and(|w| FILLER.contains(&w.as_str())) {
        tokens.remove(0);
    }
    !tokens.is_empty() && tokens.iter().any(|w| YES.contains(&w.as_str())) && tokens.iter().all(|w| YES.contains(&w.as_str()) || POLITE.contains(&w.as_str()))
}

/// She says nothing to his words, and the triage file says why. `dropped`: the question they took back.
pub(super) fn stay_quiet(turn: &Turn, dropped: Option<usize>, why: &str) {
    let &Turn { store, cfg, rt, his, words, started, .. } = turn;
    // Typed words are always to her, and so are the words that stop her.
    let overheard = his.heard.as_ref().filter(|_| !is_hold_phrase(words) && !is_halt(words));
    match overheard {
        Some(heard) => {
            // No prompt and no line to the lead has them from now on. Nor do they take back what he had asked her.
            {
                let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
                call.forget_turns(&heard.rows());
                dropped.into_iter().for_each(|item| call.reopen_item(item));
            }
            let_wait(store, cfg, rt, his, heard, words.to_owned());
        }
        None => {
            his.said_to_her();
            rt.call.lock().unwrap_or_else(|e| e.into_inner()).mark_turn_quiet(&his.ask_id);
        }
    }
    let ms = started.elapsed().as_millis() as u64;
    let heard_words = if overheard.is_some() { "" } else { words };
    append_triage_ledger(store, &his.ask_id, None, heard_words, &cfg.seat, &[], Some(1.0), false, why, ms, ms, &[], "", "");
}

#[cfg(test)]
mod tests {
    use super::plain_yes;

    #[test]
    fn a_plain_yes_is_the_whole_utterance_of_assent() {
        for yes in ["yes", "Yes.", "yeah", "yep!", "yup", "um yes", "well, yes please", "yes, thanks", "so yeah please"] {
            assert!(plain_yes(yes), "{yes}");
        }
        for no in ["", "ok", "okay", "sure", "yes but wait", "yes tell the lead", "yeah I said yes", "yes? what card", "no", "maybe", "yes yes no", "the yes card", "ok computer"] {
            assert!(!plain_yes(no), "{no}");
        }
    }
}
