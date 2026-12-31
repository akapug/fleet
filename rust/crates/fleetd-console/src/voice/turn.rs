//! One turn of his, from his words to the last row about it.

use super::after_call::says_no_answer;
use super::answers::release_held_answers;
use super::briefing::LiveDigest;
use super::call_record::{ItemState, TurnSource};
use super::front::FrontRuntime;
use super::heard::{
    what_he_wants, Wants, LONG_TALK,
    asks_for_the_unheard, let_wait, maybe_join_cut_sentence, take_overheard, SaidNear, I_HEAR_YOU, NOT_MEANT_FOR_ME, SHALL_I_PASS_IT_ON, TELL_WHOM, WAS_THAT_FOR_ME,
};
use super::her_words::{
    asks_what_he_means, claims_agent_asked, claims_asked_before, knows_nothing_of_it, offers_to_ask, only_says_she_looks, promises_later, promises_lookup_or_check,
};
use super::his_words::{
    asked_whom, asks_her_to, classify_pass_policy, corrects_her, hand_on, has_consent_word, is_halt, is_his_subject, is_hold_phrase, is_pure_small_talk, is_question,
    looks_like_action_request, may_be_said_near, may_be_to_others, named_in, only_praises, reports_good_news, says_it_was_for_her, says_yes, speaks_to_her,
    wants_it_handed_on, wants_somebody_asked, wants_telling, wishes_for_the_voice, HandOn, PassPolicy,
};
use super::line::{ends_the_half, straight_line};
use super::lookups::LookResult;
use super::look_rounds::{answers_herself, reaches_him, recover_missing_lookup, run_talk_lookup_rounds, says_it_herself, search_for, Filler};
use super::names::is_name_of;
use super::outgoing::{
    execute_talk_asks, execute_talk_pass, resolve_talk_pass, talk_fallback_to_lead, watch_given, whom_he_means, DUPLICATE_ORDER_WINDOW_MS, FAULT, Giving, HisWords,
};
use super::parser::{AskCmd, Directive, LookCmd, PassCmd, StreamEvent, TalkStreamParser};
use super::projects::spoken_seat_label;
use super::prompt::{question_of, talk_messages, talk_prefix, talk_turn_body};
use super::say::{append_front_reply_or_dm, append_triage_ledger, say_front, say_without_model, PLAIN_FAILURE_LINE};
use super::settings::FrontConfig;
use super::stream::{llm_request_target, stream_chat_completion, LlmPriority, StreamOutcome, TOTAL_STREAM_TIMEOUT_S};
use super::text::unsaid_in;
use super::told_by_code::{asks_for_overall_report, told_by_code, Told};
use super::tone::{is_musing, is_wish, says_more, Tone};
use fleetd_chat::store::ChatStore;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Continuation-row batching threshold after Row 1 lands immediately.
const CONTINUATION_BATCH_CHARS: usize = 140;

/// How long a fault he tells waits for the model's one line about it.
const FAULT_LINE_WAIT: Duration = Duration::from_secs(1);

/// An answer of the code's own: on the sheet, then one row for each of its parts. `alone`: no agent is asked beside it, so the
/// turn's line is written here. Gives back when the first row stood, and the rows.
#[allow(clippy::too_many_arguments)]
fn say_told(
    store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, digest: &LiveDigest, started: Instant, his_words: &str, told: &Told, alone: bool,
) -> (Option<u64>, Vec<String>) {
    {
        let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        let what = told.what;
        let item = call.add_item("all", &format!("looked {what} all"), &format!("{what}:all"), &digest.ask_id, None);
        call.finish_item(item, ItemState::Back, Some(&told.read.join(" ")), if what == "landed" { "lands" } else { what });
        call.mark_item_read(item);
    }
    let (mut row1_ms, mut spoken) = (None, Vec::new());
    for part in &told.read {
        if say_front(store, cfg, digest, rt, part) {
            row1_ms.get_or_insert_with(|| started.elapsed().as_millis() as u64);
            spoken.push(part.clone());
        }
    }
    if alone {
        let ms = row1_ms.unwrap_or_else(|| started.elapsed().as_millis() as u64);
        let why = if told.what == "projects" { "projects told by their leads' sentences" } else { "landings told by the code" };
        append_triage_ledger(store, &digest.ask_id, None, his_words, &cfg.seat, &[], Some(1.0), false, why, started.elapsed().as_millis() as u64, ms, &[], &told.read.join(" "), "");
    }
    (row1_ms, spoken)
}

/// One turn of his, from his words to the last row about it.
pub(super) fn run_talk_turn(
    store: &ChatStore,
    owner_name: &str,
    utterance: &str,
    digest: &LiveDigest,
    cfg: &FrontConfig,
    rt: &FrontRuntime,
) {
    let started = Instant::now();
    let mut waited = take_overheard(&rt.overheard, |call, _| call == &digest.call && says_it_was_for_her(utterance, &cfg.seat));
    // The last words were for her: they are his turn, and what he says now has no answer of its own.
    let brought = waited.pop().and_then(|mut last| {
        last.heard.take()?.keep();
        digest.said_to_her();
        rt.call.lock().unwrap_or_else(|e| e.into_inner()).mark_turn_quiet(&digest.ask_id);
        Some((LiveDigest { ask_id: std::mem::take(&mut last.row), heard: None, ..digest.clone() }, std::mem::take(&mut last.words)))
    });
    let digest = brought.as_ref().map_or(digest, |(digest, _)| digest);
    // "Grinch on" is a whole sentence of his, though it ends like half of one.
    let sets_tone = Tone::asked_for(utterance);
    // Turn 15: wait up to 8 s on mid-thought cut sentences and join with continuation (also after nudge).
    let words = if let Some((_, words)) = &brought { Some(words.clone()) } else if sets_tone.is_some() || ends_the_half(store, utterance, digest, cfg, rt) { Some(utterance.to_owned()) } else { maybe_join_cut_sentence(store, utterance, digest, cfg, rt, started) };
    let Some(mut effective_utterance) = words else {
        return;
    };
    // He has gone on: the words before these were not for her.
    drop(take_overheard(&rt.overheard, |call, _| call == &digest.call));
    let hold_phrase = is_hold_phrase(&effective_utterance);
    if hold_phrase {
        // Item (5): park returning answers immediately whenever the owner says "hold on",
        // regardless of whether the model writes @quiet.
        let mut state = rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = true;
    } else {
        let missed = {
            let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
            call.go_on();
            call.unheard_answer()
        };
        if !missed.is_empty() && asks_for_the_unheard(&effective_utterance, &digest.routing_seat_names()) {
            rt.turn_seq.fetch_add(1, Ordering::SeqCst);
            say_without_model(store, cfg, rt, digest, started, &effective_utterance, &missed, "what he hung up on");
            release_held_answers(store, cfg, rt);
            return;
        }
        release_held_answers(store, cfg, rt);
    }

    if sets_tone.is_none() {
        let Some(hers) = straight_line(store, owner_name, effective_utterance, digest, cfg, rt, started) else { return };
        effective_utterance = hers;
    }

    let fixed = match sets_tone {
        // The tone is kept for the page too, so a call does not set it.
        Some(_) if digest.via == TurnSource::Phone => Some(("My tone is set on the page, not by phone.", "tone asked by phone")),
        Some(tone) => Some((tone.keep(&store.global_dir).map_or_else(
            |e| {
                eprintln!("fleetd-console: voice tone not kept: {e}");
                "I could not keep that."
            },
            |()| tone.confirms(),
        ), "tone set by his word")),
        None => cfg.tone.ends_topic(&effective_utterance).map(|said| (said, "he ended the topic")),
    };
    if let Some((said, why)) = fixed {
        rt.turn_seq.fetch_add(1, Ordering::SeqCst);
        let _ = rt.call.lock().unwrap_or_else(|e| e.into_inner()).close_out_for_change(&effective_utterance);
        say_without_model(store, cfg, rt, digest, started, &effective_utterance, said, why);
        return;
    }

    let mut receivers = digest.routing_seat_names();
    let projects = rt.names.get(store, &cfg.lead);
    receivers.extend_from_slice(&projects.receivers);
    let policy = classify_pass_policy(&effective_utterance, &receivers);
    let hand_kind = hand_on(&effective_utterance, &receivers);
    let him = whom_he_means(rt, cfg, digest, &effective_utterance, &receivers);
    if him == Some(None) {
        rt.turn_seq.fetch_add(1, Ordering::SeqCst);
        say_without_model(store, cfg, rt, digest, started, &effective_utterance, TELL_WHOM, "nobody was named");
        return;
    }
    // Good news is thanked and sent to nobody. After a question of hers it is his answer, which the turn reads.
    if reports_good_news(&effective_utterance, &receivers) && !rt.call.lock().unwrap_or_else(|e| e.into_inner()).last_spoken().is_some_and(|said| said.ends_with('?')) {
        rt.turn_seq.fetch_add(1, Ordering::SeqCst);
        say_without_model(store, cfg, rt, digest, started, &effective_utterance, "Glad to hear it. Thank you.", "good news");
        return;
    }
    if policy == PassPolicy::FrontQuestion && !cfg.one_loop {
        if let Some(said) = crate::voice::lookups::agent_answer(&rt.lookups, &effective_utterance).or_else(|| crate::voice::lookups::computer_answer(&rt.lookups, &effective_utterance)) {
            rt.turn_seq.fetch_add(1, Ordering::SeqCst);
            say_without_model(store, cfg, rt, digest, started, &effective_utterance, &said, "a state the code reads itself");
            return;
        }
    }
    let tone = cfg.tone.for_turn(&effective_utterance, &receivers);
    // Under the challenge a musing is only talked about, and a wish goes to the lead as without it, with a question back to him.
    let musing = tone == Tone::Challenging && is_musing(&effective_utterance);
    let mut wish = tone == Tone::Challenging && policy == PassPolicy::FrontQuestion && is_wish(&effective_utterance, &receivers);
    let mut wanted = !musing && looks_like_action_request(&effective_utterance, &receivers);
    let mut his = HisWords::of(&rt.call, digest, &effective_utterance, &receivers);
    // He orders nothing, has nobody asked and says no yes to a question of hers ("make sure" is none): that there is work for an
    // agent in it is a guess. Words that only point back are looked at with those they point at.
    let after_her_question = rt.call.lock().unwrap_or_else(|e| e.into_inner()).last_spoken().is_some_and(|said| said.ends_with('?'));
    let on_a_guess = policy == PassPolicy::FrontQuestion && hand_kind == HandOn::No && his.to.is_none() && (his.before.is_empty() || !wants_it_handed_on(&effective_utterance))
        && !(after_her_question && has_consent_word(&effective_utterance)) && !wants_somebody_asked(&effective_utterance, &receivers);
    // His yes to "Was that for me?" says whom his words were for, not that they ask for work: they are looked at themselves. His yes
    // to "Shall I pass that on?" is an order.
    let yes_to = {
        let call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        [WAS_THAT_FOR_ME, SHALL_I_PASS_IT_ON].iter().find_map(|question| Some((*question, call.asked_about(question, &digest.ask_id)?)))
    }
    .filter(|(_, first)| !first.trim_end().ends_with('?') && says_yes(&effective_utterance, cfg, &receivers));
    let for_her = yes_to.as_ref().filter(|(question, _)| *question == WAS_THAT_FOR_ME).map(|(_, first)| first.as_str());
    let judged = std::cell::OnceCell::new();
    let guessed = [&his.before[..], &[effective_utterance.clone()]].concat().join(" ");
    let wants = || match for_her.or(on_a_guess.then_some(guessed.as_str())) {
        Some(words) => *judged.get_or_init(|| what_he_wants(&rt.gate, words, cfg)),
        None => Wants::Work,
    };
    if (wanted || his.fault.is_some()) && wants().no_work() {
        wanted = false;
        his.fault = None;
    }
    // A long talk with work in it goes to the lead even when no listed word stands in it and the model only talks along.
    if !wanted && !musing && his.fault.is_none() && on_a_guess && effective_utterance.split_whitespace().count() >= LONG_TALK {
        wanted = wants() == Wants::Work;
    }
    // Nothing of it goes to an agent on a guess, the model's or ours. An answer to what she asked him is said to her.
    let beside = digest.heard.is_some() && policy == PassPolicy::FrontQuestion && hand_kind == HandOn::No && his.fault.is_none() && his.before.is_empty()
        && may_be_to_others(&effective_utterance, &receivers) && !corrects_her(&effective_utterance)
        && !rt.call.lock().unwrap_or_else(|e| e.into_inner()).last_spoken().is_some_and(|said| said.ends_with('?'));
    let asks_for_work = wanted && !beside;
    // His words of this turn go to an agent: a question back to him beside that would be the second of two answers.
    let goes_out = policy == PassPolicy::OwnerPass
        || his.fault.is_some()
        || hand_kind == HandOn::Question
        || (policy != PassPolicy::Drop && asks_for_work);

    // His answer to the question he was asked back: an addition, unless he wants something else now.
    if cfg.tone == Tone::Challenging && policy == PassPolicy::FrontQuestion && his.fault.is_none() && !musing {
        let asked_on = rt.call.lock().unwrap_or_else(|e| e.into_inner()).asked_back_on(&digest.ask_id, digest.via);
        if let Some((row, wanted)) = asked_on {
            let now = crate::voice::text::normalize_sentence(&effective_utterance);
            if now == crate::voice::text::normalize_sentence(&wanted) {
                say_without_model(store, cfg, rt, digest, started, &effective_utterance, "That is already on its way.", "the same wish again");
                return;
            }
            let points = now.split(' ').any(|w| matches!(w, "it" | "that" | "this" | "them" | "those"));
            if !looks_like_action_request(&effective_utterance, &receivers) || points || is_his_subject(&now, &[&wanted]) {
                his.adds_to = Some(row);
                wish = wish || (tone == Tone::Challenging && says_more(&effective_utterance));
            }
        }
    }

    // He wants to know something, and has nobody told, asked or set to work.
    let plain_question = policy == PassPolicy::FrontQuestion && hand_kind == HandOn::No && !asks_for_work && !wish && !musing && !hold_phrase
        && his.fault.is_none() && his.to.is_none() && his.before.is_empty() && his.adds_to.is_none() && is_question(&effective_utterance)
        && !asks_her_to(&effective_utterance) && !has_consent_word(&effective_utterance) && !wants_somebody_asked(&effective_utterance, &receivers);

    // Same order repeated within seconds: do not post it twice; say so immediately.
    if policy == PassPolicy::OwnerPass {
        let norm_order = crate::voice::call_record::order_key(&effective_utterance, digest.via);
        let already_sent = rt
            .call
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_recent_order(&norm_order, DUPLICATE_ORDER_WINDOW_MS);
        if already_sent {
            say_without_model(store, cfg, rt, digest, started, &effective_utterance, "That is already on its way.", "duplicate order suppressed");
            return;
        }
    }

    let my_seq = rt.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
    // By the same words alone the model would find again that they are not for her.
    let asked = match for_her.filter(|_| wants().no_work()) {
        Some(first) => format!("{first} {effective_utterance}"),
        None if brought.is_some() => format!("{effective_utterance} {utterance}"),
        None => effective_utterance.clone(),
    };
    let one = !effective_utterance.contains('?') && crate::voice::text::split_sentences_for_dedup(&effective_utterance).len() == 1
        && !crate::voice::text::normalize_sentence(&effective_utterance).split(' ').skip(1).any(|w| matches!(w, "and" | "also" | "but"));
    let to_him = him.clone().flatten().filter(|_| one && policy == PassPolicy::OwnerPass && his.fault.is_none());
    // What the code gives on itself, a fault to its keeper among it, goes that way with the loop too.
    let by_code = goes_out && (his.fault.is_some() || to_him.is_some() || yes_to.is_some() || wishes_for_the_voice(&effective_utterance) || wants_telling(&effective_utterance).is_some());
    if cfg.one_loop && !by_code && !hold_phrase && !wish && his.adds_to.is_none() {
        // "Yes, please do. And ..." points at what he said before it, and words that begin small are the rest of a sentence.
        let begins = crate::voice::text::split_sentences_for_dedup(&effective_utterance).into_iter().next().unwrap_or_default();
        let goes_on = digest.heard.is_some() && effective_utterance.starts_with(char::is_lowercase);
        if his.before.is_empty() && (goes_on || is_pure_small_talk(&begins) && has_consent_word(&begins)) {
            let said = rt.call.lock().unwrap_or_else(|e| e.into_inner()).he_said_before(&digest.ask_id, digest.via);
            his.before = said.into_iter().find(|said| goes_on || !is_pure_small_talk(said)).into_iter().collect();
        }
        let no = match () {
            () if hand_kind == HandOn::Forbidden => Some("he said that it is not to be passed on."),
            () if his.before.is_empty() && is_pure_small_talk(&effective_utterance) => Some("there is nothing to pass on in his words of this turn. Ask him what."),
            () if plain_question => Some("this question is yours to answer. Look it up; if nothing shows it, tell him so and offer to ask an agent."),
            () => None,
        };
        let only_talk = || policy == PassPolicy::FrontQuestion && hand_kind == HandOn::No && !asks_for_work && his.before.is_empty() && wants().no_work();
        let giving = Giving {
            only_talk: &only_talk,
            order: policy == PassPolicy::OwnerPass && hand_kind != HandOn::Question,
            question: hand_kind == HandOn::Question || effective_utterance.trim_end().ends_with('?'),
            must: policy == PassPolicy::OwnerPass || hand_kind == HandOn::Question,
            to: him.flatten().or_else(|| named_in(&effective_utterance, &receivers)),
            no,
            his: &his,
        };
        let changed = {
            let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
            let changed = call.close_out_for_change(&effective_utterance);
            call.record_owner_turn(&digest.ask_id, &effective_utterance, digest.via);
            changed
        };
        let near = (digest.heard.is_some() && !goes_out && !after_her_question && may_be_said_near(&effective_utterance, &receivers))
            .then(|| SaidNear::ask(&rt.gate, cfg, &effective_utterance));
        match super::one_loop::answer(store, owner_name, &asked, &projects, &giving, digest, cfg, rt, my_seq, started, near) {
            Some(given) => watch_given(store, owner_name, &effective_utterance, given, &projects.spoken, digest, cfg, rt, my_seq),
            None => stay_quiet(store, cfg, rt, digest, started, &effective_utterance, changed, "quiet: not said to her"),
        }
        return;
    }
    let changed;
    let (system_prefix, briefing_block, messages) = {
        let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        changed = call.close_out_for_change(&effective_utterance);
        call.record_owner_turn(&digest.ask_id, &effective_utterance, digest.via);
        (
            talk_prefix(digest, &call, &projects.spoken, cfg.tone),
            call.status_now(digest),
            talk_messages(digest, &call, &projects.spoken, Some(&digest.ask_id), cfg.tone, &asked),
        )
    };

    let first_timeout = fleetd_infra::time::safe_duration_secs(cfg.timeout_s);
    let total_timeout = fleetd_infra::time::safe_duration_secs(TOTAL_STREAM_TIMEOUT_S);
    // "Was that for me?" "Yes.": the words she asked about go to the lead now, once, when there is work in them; the answer to any
    // other is hers.
    if let Some((_, first)) = yes_to.as_ref().filter(|_| !wants().no_work()) {
        his.before = vec![first.clone()];
        let to = PassCmd { target: "lead".to_owned(), reason: String::new() };
        execute_talk_pass(
            store, owner_name, &his, digest, cfg, rt, my_seq, started, &mut None, &["I asked the lead.".to_owned()], &system_prefix, &briefing_block, &to, &[],
            true, &mut Vec::new(), &[],
        );
        return;
    }
    if his.fault.is_none() && policy != PassPolicy::Drop && hand_kind != HandOn::Forbidden && wishes_for_the_voice(&effective_utterance) {
        let to = PassCmd { target: "lead".to_owned(), reason: String::new() };
        execute_talk_pass(
            store, owner_name, &his, digest, cfg, rt, my_seq, started, &mut None, &[], &system_prefix, &briefing_block, &to, &[], false, &mut Vec::new(), &[],
        );
        return;
    }
    // What he wants to be told later goes to the lead now, as his order; no model is asked and no question comes back.
    if let Some(reminded) = wants_telling(&effective_utterance).filter(|_| his.fault.is_none()) {
        his.back = true;
        let will = if reminded { "remind" } else { "tell" };
        let said = format!("I can't call you back myself. I gave that to the lead, who will {will} you.");
        let to = PassCmd { target: "lead".to_owned(), reason: String::new() };
        execute_talk_pass(
            store, owner_name, &his, digest, cfg, rt, my_seq, started, &mut None, &[said], &system_prefix, &briefing_block, &to, &[], false, &mut Vec::new(), &[],
        );
        return;
    }
    if let Some(name) = to_him {
        // "lead" is his own word for it; any other name is the seat his words resolve to, as it is spoken.
        let seat = resolve_talk_pass(store, cfg, digest, &effective_utterance, &name).ok().and_then(|r| r.target).filter(|_| name != "lead");
        let said = format!("I told {}.", seat.map_or_else(|| "the lead".to_owned(), |s| spoken_seat_label(store, &cfg.lead, &s).replacen("The ", "the ", 1)));
        let to = PassCmd { target: name, reason: String::new() };
        execute_talk_pass(
            store, owner_name, &his, digest, cfg, rt, my_seq, started, &mut None, &[said], &system_prefix, &briefing_block, &to, &[], false, &mut Vec::new(), &[],
        );
        return;
    }
    if let Some(told) = told_by_code(store, &rt.lookups, &rt.call, cfg, digest, &effective_utterance, &receivers).filter(|_| !musing && his.fault.is_none()) {
        // Beside the landings the fleet lead is asked too.
        let alone = told.what == "projects" || plain_question;
        let (mut row1_ms, mut spoken_log) = say_told(store, cfg, rt, digest, started, &effective_utterance, &told, alone);
        if alone {
            return;
        }
        let lead = AskCmd { target: "lead".to_owned(), question: effective_utterance.clone() };
        execute_talk_asks(
            store, owner_name, &his, digest, cfg, rt, my_seq, started, &mut row1_ms, &["I asked the lead too.".to_owned()],
            &system_prefix, &briefing_block, &[lead], &[], &mut spoken_log, &[],
        );
        return;
    }
    let body = talk_turn_body(cfg, messages);

    let tried = rt.tries.take(&question_of(&body, &asked));
    let permit = if tried.is_some() { None } else { rt.gate.acquire(LlmPriority::OwnerTurn(my_seq), first_timeout) };
    if tried.is_none() && permit.is_none() {
        talk_fallback_to_lead(
            store,
            owner_name,
            &effective_utterance,
            digest,
            cfg,
            rt,
            started,
            None,
            "voice line busy",
            false,
        );
        return;
    }

    // Words with nothing of our work in them may be said to somebody near him. "With milk." after a question of hers is his answer.
    let answers_her = !effective_utterance.trim_end().ends_with('?') && effective_utterance.split_whitespace().count() < 5
        && rt.call.lock().unwrap_or_else(|e| e.into_inner()).last_spoken().is_some_and(|said| said.ends_with('?'));
    let may_be_near = digest.heard.is_some() && his.fault.is_none() && his.before.is_empty() && his.adds_to.is_none() && !answers_her;
    let mut near = (may_be_near && may_be_said_near(&effective_utterance, &receivers)).then(|| {
        let asked = tried.as_ref().and_then(|tried| tried.near.lock().unwrap_or_else(|e| e.into_inner()).take());
        asked.unwrap_or_else(|| SaidNear::ask(&rt.gate, cfg, &effective_utterance))
    });
    let mut said_near = false;

    let (endpoint, headers) = llm_request_target(cfg, LlmPriority::OwnerTurn(my_seq));
    let mut parser = TalkStreamParser::new();
    let mut events = Vec::new();
    let mut row1_ms: Option<u64> = None;
    let mut cont_buf: Vec<String> = Vec::new();
    let mut cont_chars: usize = 0;
    let mut held_ask_sentences: Vec<String> = Vec::new();
    let mut asked_back: Vec<String> = Vec::new();
    let mut spoken_log: Vec<String> = Vec::new();
    let mut cut_log: Vec<String> = Vec::new();
    let mut looks: Vec<LookCmd> = Vec::new();
    let mut asks: Vec<AskCmd> = Vec::new();
    let mut pass: Option<PassCmd> = None;
    let mut saw_quiet = false;
    let unsaid = std::cell::Cell::new(false);
    let filler = Filler::default();
    // Of himself and of the call itself no look-up knows more than she.
    let looks_first = plain_question && !crate::voice::text::normalize_sentence(&effective_utterance).split(' ').any(|w| matches!(w, "i" | "im" | "me" | "my" | "mine" | "you" | "your" | "youre"));
    let nothing_here: std::cell::RefCell<Vec<String>> = std::cell::RefCell::default();

    let write_spoken_row = |text: &str,
                            force: bool,
                            row1_ms: &mut Option<u64>,
                            spoken_log: &mut Vec<String>,
                            cut_log: &mut Vec<String>|
     -> bool {
        let cut = rt.call.lock().unwrap_or_else(|e| e.into_inner()).is_cut_in(&digest.ask_id);
        if cut {
            cut_log.push(text.to_owned());
            return false;
        }
        let filtered = if force { text.trim().to_owned() } else { unsaid_in(spoken_log, text) };
        if filtered.is_empty() {
            return false;
        }
        match append_front_reply_or_dm(store, &cfg.seat, &digest.ask_id, &filtered) {
            Ok(row_id) => {
                if row1_ms.is_none() {
                    *row1_ms = Some(started.elapsed().as_millis() as u64);
                }
                spoken_log.push(filtered.clone());
                rt.call
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_front_row(&row_id, &digest.ask_id, &filtered);
                true
            }
            Err(e) => {
                eprintln!("fleetd-console: voice-front talk row write failed: {e}");
                false
            }
        }
    };

    let flush_cont = |cont_buf: &mut Vec<String>,
                      cont_chars: &mut usize,
                      row1_ms: &mut Option<u64>,
                      spoken_log: &mut Vec<String>,
                      cut_log: &mut Vec<String>| {
        if cont_buf.is_empty() {
            return;
        }
        let batch = std::mem::take(cont_buf).join(" ");
        *cont_chars = 0;
        let _ = write_spoken_row(&batch, false, row1_ms, spoken_log, cut_log);
    };

    let handle_event = |ev: StreamEvent,
                        row1_ms: &mut Option<u64>,
                        spoken_log: &mut Vec<String>,
                        cut_log: &mut Vec<String>,
                        cont_buf: &mut Vec<String>,
                        cont_chars: &mut usize,
                        held_ask: &mut Vec<String>,
                        asked_back: &mut Vec<String>,
                        looks: &mut Vec<LookCmd>,
                        asks: &mut Vec<AskCmd>,
                        pass: &mut Option<PassCmd>,
                        saw_quiet: &mut bool| {
        match ev {
            StreamEvent::Sentence(sent) => {
                // Of a wish he hears who has it first, and the question behind that.
                if wish {
                    asked_back.push(sent);
                    return;
                }
                if musing && promises_lookup_or_check(&sent) {
                    unsaid.set(true);
                    return;
                }
                // Guard §0e #2: hold sentences claiming "I asked / sending to..." until the room row exists.
                // So is a promise to come back to him, unless an answer is already on its way.
                let unkept = || promises_later(&sent) && rt.call.lock().unwrap_or_else(|e| e.into_inner()).out_at(crate::voice::call_record::now_epoch_ms()) == 0;
                if claims_agent_asked(&sent) || unkept() {
                    held_ask.push(sent);
                    return;
                }
                // Of a fault he hears who has it, and behind it one of these.
                if his.fault.is_some() || (goes_out && (asks_what_he_means(&sent) || offers_to_ask(&sent))) {
                    asked_back.push(sent);
                    return;
                }
                // That she has nothing of it is no answer before she has looked.
                if looks_first && (knows_nothing_of_it(&sent) || (offers_to_ask(&sent) && !nothing_here.borrow().is_empty())) {
                    nothing_here.borrow_mut().push(sent);
                    return;
                }
                if tone.withholds(&sent) {
                    unsaid.set(true);
                    return;
                }
                if only_says_she_looks(&sent) {
                    filler.hold(sent);
                    return;
                }
                if row1_ms.is_none() {
                    // Row 1 written IMMEDIATELY on the first finished sentence (Contract §2).
                    let _ = write_spoken_row(&sent, false, row1_ms, spoken_log, cut_log);
                } else {
                    *cont_chars += sent.chars().count();
                    cont_buf.push(sent);
                    if cont_buf.len() >= 2 || *cont_chars >= CONTINUATION_BATCH_CHARS {
                        flush_cont(cont_buf, cont_chars, row1_ms, spoken_log, cut_log);
                    }
                }
            }
            StreamEvent::Directive(Directive::Look(cmd)) => {
                if looks.len() < crate::voice::parser::MAX_LOOKS_PER_TURN {
                    looks.push(cmd);
                }
            }
            StreamEvent::Directive(Directive::Ask(cmd)) => {
                if asks.len() < crate::voice::parser::MAX_ASKS_PER_TURN {
                    asks.push(cmd);
                }
            }
            StreamEvent::Directive(Directive::Pass(cmd)) => {
                if pass.is_none() {
                    *pass = Some(cmd);
                }
            }
            StreamEvent::Directive(Directive::Quiet) => {
                *saw_quiet = true;
            }
        }
    };

    // A fault goes out with his own words, so the model has a second to put it into one line of its own, and no more.
    let (first_timeout, total_timeout) = if his.fault.is_some() { (FAULT_LINE_WAIT, FAULT_LINE_WAIT) } else { (first_timeout, total_timeout) };
    let on_delta = |delta: &str| {
            parser.push(delta, &mut events);
            said_near = said_near || !events.is_empty() && near.take().is_some_and(SaidNear::holds);
            if said_near {
                events.clear();
                return true;
            }
            for ev in events.drain(..) {
                handle_event(
                    ev,
                    &mut row1_ms,
                    &mut spoken_log,
                    &mut cut_log,
                    &mut cont_buf,
                    &mut cont_chars,
                    &mut held_ask_sentences,
                    &mut asked_back,
                    &mut looks,
                    &mut asks,
                    &mut pass,
                    &mut saw_quiet,
                );
            }
            row1_ms.is_some()
                || !held_ask_sentences.is_empty()
                || !asked_back.is_empty()
                || unsaid.get()
                || !nothing_here.borrow().is_empty()
                || filler.line().is_some()
                || saw_quiet
                || parser.saw_self_talk()
    };
    let outcome = match tried {
        Some(tried) => tried.follow(first_timeout, total_timeout, on_delta),
        None => stream_chat_completion(&rt.gate, &endpoint, &body, &headers, first_timeout, total_timeout, on_delta),
    };
    drop(permit);
    if rt.closing.load(Ordering::SeqCst) {
        return;
    }

    if said_near || near.take().is_some_and(SaidNear::holds) {
        stay_quiet(store, cfg, rt, digest, started, &effective_utterance, changed, "quiet: said to somebody near him");
        return;
    }

    match outcome {
        StreamOutcome::FailedBeforeFirstSentence(why) if his.fault.is_none() => {
            if row1_ms.is_none() && held_ask_sentences.is_empty() {
                talk_fallback_to_lead(
                    store,
                    owner_name,
                    &effective_utterance,
                    digest,
                    cfg,
                    rt,
                    started,
                    row1_ms,
                    &format!("model timeout or error: {why}"),
                    false,
                );
                return;
            }
        }
        StreamOutcome::FailedMidStream(why) if his.fault.is_none() => {
            // Contract §5: if it dies after the first sentence, say "One moment." then pass on.
            flush_cont(&mut cont_buf, &mut cont_chars, &mut row1_ms, &mut spoken_log, &mut cut_log);
            let _ = write_spoken_row("One moment.", true, &mut row1_ms, &mut spoken_log, &mut cut_log);
            talk_fallback_to_lead(
                store,
                owner_name,
                &effective_utterance,
                digest,
                cfg,
                rt,
                started,
                row1_ms,
                &format!("stream dropped mid-answer: {why}"),
                true,
            );
            return;
        }
        _ => {
            parser.finish(&mut events);
            for ev in events.drain(..) {
                handle_event(
                    ev,
                    &mut row1_ms,
                    &mut spoken_log,
                    &mut cut_log,
                    &mut cont_buf,
                    &mut cont_chars,
                    &mut held_ask_sentences,
                    &mut asked_back,
                    &mut looks,
                    &mut asks,
                    &mut pass,
                    &mut saw_quiet,
                );
            }
            flush_cont(&mut cont_buf, &mut cont_chars, &mut row1_ms, &mut spoken_log, &mut cut_log);
        }
    }

    // Nothing but praise, which the tone does not say.
    if unsaid.get() && filler.line().is_none() && row1_ms.is_none() && !saw_quiet && held_ask_sentences.is_empty() && asked_back.is_empty() && looks.is_empty() && asks.is_empty() && pass.is_none() {
        let _ = write_spoken_row("Noted.", true, &mut row1_ms, &mut spoken_log, &mut cut_log);
    }

    // Item (5): guard @ask against hold phrases, forbidden hand-ons ("don't tell the lead"),
    // and pure small talk without an explicit consent word ("yes"/"sure"/"please").
    if !asks.is_empty()
        && (hold_phrase
            || hand_kind == HandOn::Forbidden
            || (is_pure_small_talk(&effective_utterance) && !has_consent_word(&effective_utterance)))
    {
        asks.clear();
    }
    if (!asks.is_empty() || pass.is_some()) && hand_kind == HandOn::No && policy == PassPolicy::FrontQuestion && only_praises(&effective_utterance) {
        asks.clear();
        pass = None;
        held_ask_sentences.clear();
        if row1_ms.is_none() {
            let _ = write_spoken_row("Glad to hear it. Thank you.", true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        }
    }

    // It does not know what he means: he is asked, and no agent is woken with a guess (nor with "I asked").
    let ask_him = !goes_out && (parser.unsure() || spoken_log.iter().any(|s| asks_what_he_means(s)));
    if ask_him {
        asks.clear();
        pass = None;
        held_ask_sentences.clear();
    }

    // A musing has nothing to do in it: he is asked back, and no agent is woken.
    if musing && !saw_quiet {
        looks.clear();
        asks.clear();
        held_ask_sentences.clear();
        pass = None;
        if row1_ms.is_none() {
            let _ = write_spoken_row("What would that change?", true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        }
    }

    // The very agent he named is no guess of the model's: what he wants to know of it is asked of it. He asked for one
    // agent's report, and a search of the rooms took the place of that agent.
    let of_named = policy == PassPolicy::FrontQuestion && hand_kind == HandOn::No && his.fault.is_none()
        && asks.iter().map(|a| &a.target).chain(pass.iter().map(|p| &p.target)).any(|t| named_in(&effective_utterance, std::slice::from_ref(t)).is_some_and(|name| name != "lead"));
    let hand_kind = if of_named { HandOn::Question } else { hand_kind };

    // What he only wants to know goes to no agent on the model's guess, not even as a fault: she looks it up herself, also when the
    // model had no answer at all, and offers to ask when that finds nothing.
    let no_answer = !saw_quiet && !parser.unsure() && filler.line().is_none() && looks.is_empty() && held_ask_sentences.is_empty() && asked_back.is_empty()
        && cut_log.is_empty() && spoken_log.iter().all(|s| says_no_answer(s) && !promises_lookup_or_check(s));
    // One that takes the place of a question that is out goes the same way.
    let plain_question = plain_question && changed.is_none() && !of_named;
    if plain_question && !ask_him && (pass.is_some() || !asks.is_empty() || no_answer) {
        pass = None;
        asks.clear();
        held_ask_sentences.clear();
        if looks.is_empty() {
            looks.push(search_for(&effective_utterance, &[]));
        }
    } else if row1_ms.is_none() && looks.is_empty() && !nothing_here.borrow().is_empty() {
        let _ = write_spoken_row(&nothing_here.take().join(" "), true, &mut row1_ms, &mut spoken_log, &mut cut_log);
    }

    // The model's guess is asked about like ours, also one it only tells of. What he only wants to know she looks up herself.
    let tells_of_it = !held_ask_sentences.is_empty()
        && !(rt.call.lock().unwrap_or_else(|e| e.into_inner()).has_asked() && held_ask_sentences.iter().all(|s| claims_asked_before(s)));
    let mut no_work = false;
    if (pass.is_some() || !asks.is_empty() || tells_of_it) && his.fault.is_none() && !asks_for_work && !wish && !of_named && his.adds_to.is_none() && wants().no_work() {
        no_work = true;
        pass = None;
        asks.clear();
        held_ask_sentences.clear();
        if looks.is_empty() && wants() == Wants::ToKnow {
            looks.push(search_for(&effective_utterance, &[]));
        } else if looks.is_empty() && row1_ms.is_none() {
            let hers = answers_herself(&asked, &system_prefix, &briefing_block, cfg, rt, my_seq);
            if !hers.is_empty() {
                let _ = write_spoken_row(&hers, true, &mut row1_ms, &mut spoken_log, &mut cut_log);
            }
        }
    }

    // A fault goes out in the same turn, and nothing is looked up first; the model's own line about it is the summary.
    if hand_kind == HandOn::No && policy == PassPolicy::FrontQuestion && his.fault.is_none() && his.to.is_none() && pass.as_ref().is_some_and(|p| p.target == FAULT) {
        his.fault = Some(his.subject().to_owned());
    }
    if his.fault.is_some() {
        let reason = pass.take().map(|p| p.reason).or_else(|| asks.pop().map(|a| a.question)).unwrap_or_default();
        pass = Some(PassCmd { target: FAULT.to_owned(), reason });
        looks.clear();
        asks.clear();
        held_ask_sentences.clear();
    } else if let Some(order) = pass.as_mut().filter(|p| p.target == FAULT) {
        order.target = "lead".to_owned();
    }

    // A wish of his goes to the lead now, and nothing is looked up first; what the model makes of it is one question to him.
    if wish && !saw_quiet {
        let question = asked_back.drain(..).rev().find(|s| {
            s.ends_with('?')
                && !offers_to_ask(s)
                && !claims_agent_asked(s)
                && !tone.withholds(s)
        });
        his.asked_back = Some(question.unwrap_or_default());
        if his.fault.is_none() {
            let reason = pass.take().map(|p| p.reason).or_else(|| asks.pop().map(|a| a.question)).unwrap_or_default();
            pass = Some(PassCmd { target: "lead".to_owned(), reason });
            looks.clear();
            asks.clear();
        }
    }
    if his.fault.is_some() {
        his.adds_to = None;
    }

    // "Ask X" is a question to X. When his words only point back it is the question he asked before, whatever the model made of it.
    if hand_kind == HandOn::Question && !ask_him && !saw_quiet {
        if let Some(order) = pass.take() {
            asks.push(AskCmd { target: order.target, question: order.reason });
        }
        if asks.is_empty() && !his.before.is_empty() {
            let target = asked_whom(&effective_utterance, &receivers).unwrap_or_else(|| "lead".to_owned());
            if row1_ms.is_none() {
                held_ask_sentences = vec![format!("I asked {target}.")];
            }
            asks.push(AskCmd { target, question: his.subject().to_owned() });
            looks.clear();
        }
    }

    // A look-up beside a question to an agent he did not order: the look-up answers him and nobody is woken. When it finds
    // nothing the voice can offer to ask, and his "yes" sends it. What it said of asking is not said either.
    if !looks.is_empty() && !asks.is_empty() && policy != PassPolicy::OwnerPass && hand_kind != HandOn::Question && !wants_somebody_asked(&effective_utterance, &receivers) {
        asks.clear();
        held_ask_sentences.clear();
    }

    // Item (6): evaluate @pass policy BEFORE "One moment." so a dropped pass never says "One moment." then nothing.
    let mut pass_dropped = false;
    if pass.is_some() && policy == PassPolicy::Drop {
        pass = None;
        pass_dropped = true;
    }

    // A guess that is held back is never dropped in silence: it may be a wish of his, and his "yes" sends it.
    if beside && (no_work && row1_ms.is_none() && looks.is_empty() || pass.is_some() || !asks.is_empty() || !held_ask_sentences.is_empty() || wanted && looks.is_empty()) {
        let question = if row1_ms.is_some() { SHALL_I_PASS_IT_ON } else { WAS_THAT_FOR_ME };
        let _ = write_spoken_row(question, true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        let ms = started.elapsed().as_millis() as u64;
        append_triage_ledger(
            store, &digest.ask_id, None, &effective_utterance, &cfg.seat, &[], Some(1.0), false, "maybe said to others", ms, row1_ms.unwrap_or(ms), &[],
            &spoken_log.join(" "), &cut_log.join(" "),
        );
        return;
    }

    let nothing = row1_ms.is_none()
        && filler.line().is_none()
        && held_ask_sentences.is_empty()
        && looks.is_empty()
        && asks.is_empty()
        && pass.is_none()
        && asked_back.is_empty()
        && cut_log.is_empty();
    let asked = !hold_phrase && effective_utterance.trim_end().ends_with('?');
    // No word at all for a remark is the same as @quiet: no agent is woken with it. A question or a wish goes to the lead below.
    let wants_something = asked || asks_for_work || policy != PassPolicy::FrontQuestion || hand_kind != HandOn::No;
    saw_quiet = saw_quiet || nothing && !wants_something && !parser.saw_json() && !parser.saw_self_talk();

    let asked_of_her = saw_quiet && !hold_phrase && policy == PassPolicy::FrontQuestion && asks_her_to(&effective_utterance);
    // And so are words he said were for her.
    if asked_of_her && asks_for_work || brought.is_some() {
        saw_quiet = false;
    }

    if saw_quiet && row1_ms.is_none() && held_ask_sentences.is_empty() && looks.is_empty() && asks.is_empty() && pass.is_none() {
        let to_her = policy == PassPolicy::FrontQuestion && !hold_phrase && !is_halt(&effective_utterance) && (!beside || speaks_to_her(&effective_utterance))
            && (wants_something || !effective_utterance.split([',', '.']).any(is_hold_phrase) && !rt.call.lock().unwrap_or_else(|e| e.into_inner()).just_said(I_HEAR_YOU));
        if asked || asked_of_her || to_her || policy == PassPolicy::OwnerPass || corrects_her(&effective_utterance) {
            let line = match () {
                () if policy == PassPolicy::OwnerPass => NOT_MEANT_FOR_ME,
                () if asked_of_her => "I can't do that from here.",
                () if corrects_her(&effective_utterance) => "You mean me. What should I do?",
                () if asked => WAS_THAT_FOR_ME,
                () if wants_something => NOT_MEANT_FOR_ME,
                () => I_HEAR_YOU,
            };
            let _ = write_spoken_row(
                line,
                true,
                &mut row1_ms,
                &mut spoken_log,
                &mut cut_log,
            );
            let elapsed_ms = started.elapsed().as_millis() as u64;
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                &effective_utterance,
                &cfg.seat,
                &[],
                Some(1.0),
                false,
                if asked_of_her { "quiet on a request" } else if asked { "quiet on a question" } else if wants_something { "quiet on owner order" } else { "quiet on a remark" },
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                &[],
                &spoken_log.join(" "),
                &cut_log.join(" "),
            );
            return;
        }
        let why = if hold_phrase { "quiet: hold on" } else { "quiet: not for voice" };
        stay_quiet(store, cfg, rt, digest, started, &effective_utterance, changed, why);
        return;
    }

    digest.said_to_her();

    // Item (6): handle dropped @pass cleanly without "One moment.".
    if pass_dropped && looks.is_empty() && asks.is_empty() {
        if hold_phrase {
            let mut state = rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner());
            state.0 = true;
            rt.call.lock().unwrap_or_else(|e| e.into_inner()).mark_turn_quiet(&digest.ask_id);
        } else if hand_kind != HandOn::Forbidden && is_pure_small_talk(&effective_utterance) && (has_consent_word(&effective_utterance) || !held_ask_sentences.is_empty()) {
            // "Yes" to its own offer is no order in his words, and "okay" from it must not sound like one that went out.
            let _ = write_spoken_row("Nothing was sent. Tell me what to pass on, and to whom.", true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        } else if row1_ms.is_none() || !held_ask_sentences.is_empty() {
            let _ = write_spoken_row("Nothing was sent.", true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        append_triage_ledger(
            store,
            &digest.ask_id,
            None,
            &effective_utterance,
            &cfg.seat,
            &[],
            Some(1.0),
            false,
            "non-relay pass suppressed",
            elapsed_ms,
            row1_ms.unwrap_or(elapsed_ms),
            &[],
            &spoken_log.join(" "),
            &cut_log.join(" "),
        );
        return;
    }

    // Only words to itself, and nothing of them was spoken: a short honest question to him, never a row to the lead.
    if parser.saw_self_talk()
        && !goes_out
        && filler.line().is_none()
        && row1_ms.is_none()
        && held_ask_sentences.is_empty()
        && looks.is_empty()
        && asks.is_empty()
        && pass.is_none()
        && cut_log.is_empty()
    {
        let words = if policy == PassPolicy::Drop {
            "Okay."
        } else if parser.unsure() {
            "What do you mean by that?"
        } else {
            PLAIN_FAILURE_LINE
        };
        let _ = write_spoken_row(words, true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        append_triage_ledger(
            store,
            &digest.ask_id,
            None,
            &effective_utterance,
            &cfg.seat,
            &[],
            None,
            false,
            "model talked to itself",
            elapsed_ms,
            row1_ms.unwrap_or(elapsed_ms),
            &[],
            &spoken_log.join(" "),
            &cut_log.join(" "),
        );
        return;
    }

    // Item (4): completed stream with empty output (or dropped JSON / unknown @ lines only).
    if nothing {
        if parser.saw_json() && policy != PassPolicy::OwnerPass {
            let _ = write_spoken_row(
                PLAIN_FAILURE_LINE,
                true,
                &mut row1_ms,
                &mut spoken_log,
                &mut cut_log,
            );
            let elapsed_ms = started.elapsed().as_millis() as u64;
            append_triage_ledger(
                store,
                &digest.ask_id,
                None,
                &effective_utterance,
                &cfg.seat,
                &[],
                None,
                true,
                "dropped json model output",
                elapsed_ms,
                row1_ms.unwrap_or(elapsed_ms),
                &[],
                &spoken_log.join(" "),
                &cut_log.join(" "),
            );
            return;
        }
        talk_fallback_to_lead(
            store,
            owner_name,
            &effective_utterance,
            digest,
            cfg,
            rt,
            started,
            row1_ms,
            if parser.saw_json() { "dropped json model output" } else { "empty model reply" },
            false,
        );
        return;
    }

    // Fault B + Turn 11: if the model promised to check/look/ask (or the owner explicitly asked to
    // ask a lead, `hand_kind == HandOn::Question`) and emitted NO @look, @ask, or @pass line,
    // ask the model ONCE MORE strictly for the directive line(s)!
    let promised = spoken_log.iter().cloned().chain(filler.line()).collect::<Vec<_>>().join(" ");
    let promised_check = promises_lookup_or_check(&promised);
    // Late, and not into a silence he asked for or behind what he has said since.
    let reaches_him = reaches_him(store, rt, digest);
    let say_late = |line: &str, row1_ms: &mut Option<u64>, spoken_log: &mut Vec<String>, cut_log: &mut Vec<String>| {
        if rt.turn_seq.load(Ordering::SeqCst) == my_seq && reaches_him() && !rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner()).0 {
            let _ = write_spoken_row(line, true, row1_ms, spoken_log, cut_log);
        }
    };
    // An agent as he hears it in the middle of a sentence.
    let called = |target: &str| {
        let label = resolve_talk_pass(store, cfg, digest, &effective_utterance, target).ok().and_then(|route| route.target).map(|seat| spoken_seat_label(store, &cfg.lead, &seat));
        label.filter(|label| label != "The fleet lead").map_or_else(|| "the lead".to_owned(), |label| label.strip_prefix("The ").map_or_else(|| label.clone(), |rest| format!("the {rest}")))
    };
    let promised_ask_without_directive = !held_ask_sentences.is_empty()
        && !(policy != PassPolicy::OwnerPass
            && rt.call.lock().unwrap_or_else(|e| e.into_inner()).has_asked()
            && held_ask_sentences.iter().all(|s| claims_asked_before(s)));
    if plain_question && !ask_him && !saw_quiet && looks.is_empty() && promised_ask_without_directive {
        held_ask_sentences.clear();
        looks.push(search_for(&effective_utterance, &[]));
    }
    if looks.is_empty()
        && asks.is_empty()
        && pass.is_none()
        && !saw_quiet
        && !pass_dropped
        && (promised_check || promised_ask_without_directive || hand_kind == HandOn::Question)
    {
        let promised_text = if promised.is_empty() { held_ask_sentences.join(" ") } else { promised };
        let recovered = filler.during(
            |line| say_late(line, &mut row1_ms, &mut spoken_log, &mut cut_log),
            || recover_missing_lookup(store, &effective_utterance, &promised_text, &system_prefix, &briefing_block, cfg, rt, my_seq),
        );
        if !recovered.looks.is_empty() {
            looks = recovered.looks;
        }
        let may_ask = !ask_him
            && !beside
            && !musing
            && !hold_phrase
            && hand_kind != HandOn::Forbidden
            && (!is_pure_small_talk(&effective_utterance) || has_consent_word(&effective_utterance));
        if !recovered.asks.is_empty() && may_ask && !plain_question && !wants().no_work() {
            asks = recovered.asks;
        }
        // She said it was handed on and wrote no line for that: the line makes it true.
        if let Some(mut order) = recovered.pass.filter(|_| !held_ask_sentences.is_empty() && asks.is_empty() && may_ask && !plain_question && !wants().no_work()) {
            if order.target == FAULT {
                his.fault = Some(his.subject().to_owned());
            } else if policy != PassPolicy::OwnerPass {
                order.target = "lead".to_owned();
            }
            pass = Some(order);
        }
        if pass.is_some() {
        } else if looks.is_empty() && asks.is_empty() && hand_kind == HandOn::Question && !ask_him && !hold_phrase {
            let target = asked_whom(&effective_utterance, &receivers).unwrap_or_else(|| "lead".to_owned());
            asks.push(AskCmd { target, question: effective_utterance.clone() });
        } else if looks.is_empty() && asks.is_empty() && may_ask && hand_kind == HandOn::No && policy == PassPolicy::FrontQuestion && !asks_for_work
            && (promised_check || held_ask_sentences.iter().any(|s| claims_agent_asked(s))) {
            // She said she would look, or ask, and named nothing to do it with: the search has every reading, and wakes nobody.
            held_ask_sentences.clear();
            looks.push(search_for(&effective_utterance, &[]));
        } else if looks.is_empty() && asks.is_empty() && promised_check && may_ask && policy != PassPolicy::Drop {
            // She said she would look and there is nothing to look with: whoever he speaks of is asked, else the lead.
            let others: Vec<String> = receivers.iter().filter(|r| !r.eq_ignore_ascii_case(&cfg.seat)).cloned().collect();
            let target = asked_whom(&effective_utterance, &others)
                .or_else(|| named_in(&effective_utterance, &others))
                .unwrap_or_else(|| "lead".to_owned());
            if held_ask_sentences.is_empty() {
                let whom = called(&target);
                held_ask_sentences.push(if policy == PassPolicy::OwnerPass { format!("I passed that on to {whom}.") } else { format!("I asked {whom} about that.") });
            }
            asks.push(AskCmd { target, question: effective_utterance.clone() });
        } else if looks.is_empty() && asks.is_empty() && promised_check {
            filler.take();
            let msg = "I could not look that up just now.";
            let _ = write_spoken_row(msg, true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        }
    }

    // A look-up answers him now and no row stands behind a later promise: it is not said, nor taken for a claim of asking.
    if !looks.is_empty() && asks.is_empty() && pass.is_none() {
        held_ask_sentences.retain(|s| !promises_later(s));
    }

    // His order goes out as his, also when the model made only a question or a look-up of it.
    if policy == PassPolicy::OwnerPass && pass.is_none() && (!asks.is_empty() || !looks.is_empty()) {
        let said = format!(" {} ", crate::voice::text::normalize_sentence(&effective_utterance));
        let handed: usize = [" tell ", " ask ", " let ", " pass ", " have "].iter().map(|verb| said.matches(verb).count()).sum();
        // One request, one line for it: the question stands for the order, so its addressee is the order's.
        let target = if asks.len() == 1 && handed == 1 {
            asks.remove(0).target
        } else {
            held_ask_sentences = vec!["I passed that on to the lead.".to_owned()];
            "lead".to_owned()
        };
        pass = Some(PassCmd { target, reason: String::new() });
    }

    // "Him" is the one named before, whoever the model gave it to.
    if let Some(him) = him.flatten().filter(|him| policy == PassPolicy::OwnerPass && !pass.as_ref().is_some_and(|p| is_name_of(&p.target, &[him]))) {
        held_ask_sentences.clear();
        pass = Some(PassCmd { target: him, reason: String::new() });
    }

    // The question back to him stands only when his words go to nobody.
    let lead_gets_it = pass.is_some()
        || !asks.is_empty()
        || (looks.is_empty() && (policy == PassPolicy::OwnerPass || asks_for_work));
    if !asked_back.is_empty() && !lead_gets_it {
        let _ = write_spoken_row(&asked_back.join(" "), true, &mut row1_ms, &mut spoken_log, &mut cut_log);
    }

    // A report over all projects is the lead's to give too: he is asked, and his own answer is spoken when it comes.
    let may_ask = !saw_quiet && !ask_him && !musing && !hold_phrase && hand_kind == HandOn::No && policy == PassPolicy::FrontQuestion;
    if may_ask && !plain_question && pass.is_none() && asks.is_empty() && asks_for_overall_report(&effective_utterance) {
        held_ask_sentences = vec!["I asked the lead too.".to_owned()];
        asks.push(AskCmd { target: "lead".to_owned(), question: effective_utterance.clone() });
    }

    // Contract §0e: before a look-up with no spoken word it is "One moment.", when the answer is late. Of a question that goes out he
    // hears whom she asked, never that she looks: nothing is looked up, and the answer may take minutes.
    let no_words = held_ask_sentences.is_empty() && his.fault.is_none() && his.asked_back.is_none();
    if row1_ms.is_none() && no_words && !looks.is_empty() {
        filler.hold("One moment.".to_owned());
    }
    if looks.is_empty() && (!asks.is_empty() || pass.is_some()) {
        filler.take();
    }
    if no_words && !asks.is_empty() {
        let mut names: Vec<String> = asks.iter().map(|ask| called(&ask.target)).collect();
        names.dedup();
        held_ask_sentences.push(format!("I asked {}.", names.join(" and ")));
    }

    let mut look_records: Vec<LookResult> = Vec::new();
    // An order beside look-ups or questions: it goes out at once and waits for none of them, and none of them drops it.
    if let Some(order) = pass.take_if(|_| !looks.is_empty() || !asks.is_empty()) {
        std::thread::scope(|scope| {
            let (mut first_ms, mut said) = (row1_ms, spoken_log.clone());
            let held = if held_ask_sentences.is_empty() && policy == PassPolicy::OwnerPass {
                vec!["I passed that on.".to_owned()]
            } else {
                held_ask_sentences.clone()
            };
            let (words, his, sys, brief, cut) = (&effective_utterance, &his, &system_prefix, &briefing_block, &cut_log);
            scope.spawn(move || {
                execute_talk_pass(
                    store, owner_name, his, digest, cfg, rt, my_seq, started, &mut first_ms, &held, sys, brief, &order, &[],
                    policy != PassPolicy::OwnerPass, &mut said, cut,
                );
            });
            if !looks.is_empty() {
                run_talk_lookup_rounds(
                    store, words, digest, cfg, rt, my_seq, sys, brief, std::mem::take(&mut looks), false, &filler, &mut look_records, &mut spoken_log, started,
                );
            }
            if !asks.is_empty() {
                execute_talk_asks(
                    store, owner_name, his, digest, cfg, rt, my_seq, started, &mut row1_ms, &[], sys, brief, &asks, &look_records,
                    &mut spoken_log, cut,
                );
            } else if !look_records.is_empty() {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                append_triage_ledger(
                    store,
                    &digest.ask_id,
                    None,
                    words,
                    &cfg.seat,
                    &[],
                    Some(1.0),
                    false,
                    "talk lookup beside order",
                    elapsed_ms,
                    row1_ms.unwrap_or(elapsed_ms),
                    &look_records,
                    &spoken_log.join(" "),
                    &cut.join(" "),
                );
            }
        });
        return;
    }

    // Execute `@look` directives (Contract §3: parallel, read-only, <= 8 s, <= 6 KB, up to 2 rounds, NEVER @pass!).
    if !looks.is_empty() {
        let mut answers = Vec::new();
        filler.during(
            |line| say_late(line, &mut row1_ms, &mut spoken_log, &mut cut_log),
            || run_talk_lookup_rounds(store, &effective_utterance, digest, cfg, rt, my_seq, &system_prefix, &briefing_block, looks, asks.is_empty() && pass.is_none(), &filler, &mut look_records, &mut answers, started),
        );
        spoken_log.extend(answers);
    }
    // Nothing came that could stand in its place.
    if let Some(line) = filler.take() {
        say_late(&line, &mut row1_ms, &mut spoken_log, &mut cut_log);
    }

    // Execute `@ask` directives (Contract §0c & §0e #2): post question as `voice-front` quoting his words,
    // flush held "I asked..." sentences ONLY after the row exists, and watch for reply -> feed back to model!
    if !asks.is_empty() {
        execute_talk_asks(
            store,
            owner_name,
            &his,
            digest,
            cfg,
            rt,
            my_seq,
            started,
            &mut row1_ms,
            &held_ask_sentences,
            &system_prefix,
            &briefing_block,
            &asks,
            &look_records,
            &mut spoken_log,
            &cut_log,
        );
        return;
    }

    // Execute `@pass` directive (Contract §5, §0e & §0f hard code guard: ONLY explicit order goes
    // in the owner's name; non-order downgrades to a question from voice-front!).
    if let Some(pass_cmd) = pass {
        if his.fault.is_some() {
            let words = |s: &str| s.split_whitespace().count();
            // Under eight words it is a word of courtesy.
            his.beside = asked_back.drain(..).filter(|s| words(s) >= 8 && says_it_herself(s) && !tone.withholds(s)).max_by_key(|s| words(s));
        }
        execute_talk_pass(
            store,
            owner_name,
            &his,
            digest,
            cfg,
            rt,
            my_seq,
            started,
            &mut row1_ms,
            &held_ask_sentences,
            &system_prefix,
            &briefing_block,
            &pass_cmd,
            &look_records,
            policy == PassPolicy::FrontQuestion,
            &mut spoken_log,
            &cut_log,
        );
        return;
    }

    // Item (4): if the model wrote an `"I asked..."` sentence WITHOUT emitting `@ask`/`@pass`,
    // check whether it was truthfully reporting an earlier ask ("I asked the lead, no answer yet");
    // otherwise NEVER leave an implied ask un-sent or uncorrected!
    if !held_ask_sentences.is_empty() {
        let already_asked = rt.call.lock().unwrap_or_else(|e| e.into_inner()).has_asked();
        if policy != PassPolicy::OwnerPass
            && already_asked
            && held_ask_sentences.iter().all(|s| claims_asked_before(s))
        {
            let spoken = held_ask_sentences.join(" ");
            let _ = write_spoken_row(&spoken, true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        } else if policy == PassPolicy::OwnerPass || asks_for_work {
            let synthetic = PassCmd {
            target: "lead".to_owned(),
            reason: String::new(),
        };
            execute_talk_pass(
                store,
                owner_name,
                &his,
                digest,
                cfg,
                rt,
                my_seq,
                started,
                &mut row1_ms,
                // Its own words may name somebody else than the one who got the row.
                &[if policy == PassPolicy::OwnerPass { "I passed that on to the lead." } else { "I asked the lead about that." }.to_owned()],
                &system_prefix,
                &briefing_block,
                &synthetic,
                &look_records,
                policy != PassPolicy::OwnerPass,
                &mut spoken_log,
                &cut_log,
            );
            return;
        } else {
            // While a question of his is out, "no agent has it" would be heard as that question never having gone.
            let out = rt.call.lock().unwrap_or_else(|e| e.into_inner()).out_at(crate::voice::call_record::now_epoch_ms()) > 0;
            let line = if out { "Nothing new was sent; what you asked is still out." } else { "I did not send a message to any agent for that." };
            let _ = write_spoken_row(line, true, &mut row1_ms, &mut spoken_log, &mut cut_log);
        }
    } else if look_records.is_empty()
        && policy != PassPolicy::Drop
        && (policy == PassPolicy::OwnerPass || asks_for_work)
    {
        // Fault E: an order or action request ("make sure ...", "I want ...", "we should ...")
        // produced neither @look, @ask nor @pass -> ask the lead in voice-front's own name (or
        // pass verbatim if OwnerPass) and say so in one short sentence so the order never vanishes!
        let synthetic = PassCmd {
            target: "lead".to_owned(),
            reason: String::new(),
        };
        let ack_hint = if policy == PassPolicy::OwnerPass {
            vec!["I passed that on to the lead.".to_owned()]
        } else {
            vec!["I asked the lead to check on that.".to_owned()]
        };
        execute_talk_pass(
            store,
            owner_name,
            &his,
            digest,
            cfg,
            rt,
            my_seq,
            started,
            &mut row1_ms,
            &ack_hint,
            &system_prefix,
            &briefing_block,
            &synthetic,
            &look_records,
            policy != PassPolicy::OwnerPass,
            &mut spoken_log,
            &cut_log,
        );
        return;
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    append_triage_ledger(
        store,
        &digest.ask_id,
        None,
        &effective_utterance,
        &cfg.seat,
        &[],
        Some(1.0),
        false,
        if look_records.is_empty() { "talk direct answer" } else { "talk with lookups" },
        elapsed_ms,
        row1_ms.unwrap_or(elapsed_ms),
        &look_records,
        &spoken_log.join(" "),
        &cut_log.join(" "),
    );
}

/// She says nothing to his words, and the triage file says why.
#[allow(clippy::too_many_arguments)]
fn stay_quiet(
    store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, digest: &LiveDigest, started: Instant, words: &str, changed: Option<usize>, why: &str,
) {
    let hold_phrase = is_hold_phrase(words);
    if hold_phrase {
        let mut state = rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = true;
    }
    // Typed words are always to her.
    let overheard = digest.heard.as_ref().filter(|_| !hold_phrase);
    match overheard {
        Some(heard) => {
            // No prompt and no line to the lead has them from now on. Nor do they take back what he had asked her.
            {
                let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
                call.forget_turns(&heard.rows());
                changed.into_iter().for_each(|item| call.reopen_item(item));
            }
            let_wait(store, cfg, rt, digest, heard, words.to_owned());
        }
        None => rt.call.lock().unwrap_or_else(|e| e.into_inner()).mark_turn_quiet(&digest.ask_id),
    }
    let ms = started.elapsed().as_millis() as u64;
    let heard_words = if overheard.is_some() { "" } else { words };
    append_triage_ledger(store, &digest.ask_id, None, heard_words, &cfg.seat, &[], Some(1.0), false, why, ms, ms, &[], "", "");
}
