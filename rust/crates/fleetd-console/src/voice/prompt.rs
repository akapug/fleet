//! What the model is asked: the rules, the talk so far, the status and his words, in one order.

use super::briefing::LiveDigest;
use super::call_sheet::CallSheetStore;
use super::settings::FrontConfig;
use super::tone::Tone;
use serde_json::{json, Value};
use std::time::Duration;

/// Completion token cap (Contract §6b: up to 600 for "tell me everything").
pub(super) const TALK_MAX_TOKENS: usize = 600;

/// The lane of a llama.cpp server that holds the long prompt, so that only its new words are read; the quick word finds
/// another one by itself. Lane 0 is there on every server; one that has no lanes ignores the field.
pub(super) const LONG_PROMPT_LANE: u8 = 0;

/// Build a streaming non-thinking OpenAI chat completion request body (Contract §1, §2b, §6b).
/// Never sends `response_format` (some local serving endpoints return 400).
pub(super) fn talk_stream_body(model: &str, max_tokens: usize, messages: Vec<Value>) -> Value {
    json!({
        "model": model,
        "temperature": 0,
        "max_tokens": max_tokens,
        "stream": true,
        "enable_thinking": false,
        "reasoning_effort": "none",
        "thinking_token_budget": 0,
        "chat_template_kwargs": {"enable_thinking": false},
        "id_slot": LONG_PROMPT_LANE,
        "messages": messages,
    })
}

/// What a turn asks the model, and a try before it.
pub(super) fn talk_turn_body(cfg: &FrontConfig, messages: Vec<Value>) -> Value {
    talk_stream_body(&cfg.model, TALK_MAX_TOKENS, messages)
}

/// Stands right before his words. The line is a call, so it is said to the model as he says it: to "you".
const HIS_WORDS: &str = "THE OWNER NOW SAYS TO YOU:";

/// The one prompt of a turn: the rules, the talk so far with the status and the sheet in it, then what changed and, last, his words. A warm-up sends the
/// same bytes without his words.
pub(super) fn talk_messages(
    digest: &LiveDigest,
    call: &CallSheetStore,
    active_projects: &[String],
    asked_row: Option<&str>,
    tone: Tone,
    his_words: &str,
) -> Vec<Value> {
    let (talk, since) = call.talk_since_warm(asked_row);
    // What "that" means stands last, right before his words: the sheet and the status between them made it mean
    // anything else. Once he has spoken over her these are the words he cut: "say that again" got him the answer
    // before them.
    let cut = call.cut_words(asked_row).map(|cut| (cut, ", until he spoke over you, and \"again\", \"your last sentence\","));
    let just_said = cut
        .or_else(|| call.last_spoken().map(|last| (last, ", and")))
        .map(|(said, until)| format!("YOU JUST SAID ALOUD{until} \"that\" or \"more\" now means this, not the sheet: \"{said}\"\n"))
        .unwrap_or_default();
    let start = format!(
        "{}{}{since}{just_said}{HIS_WORDS}",
        call.status_now(digest),
        call.sheet_now(call.told_status().unwrap_or(digest).made_ms)
    );
    let last = if his_words.is_empty() {
        start
    } else {
        let receivers = [digest.routing_seat_names(), active_projects.to_vec()].concat();
        let before = call.he_said_before(asked_row.unwrap_or_default(), digest.via);
        format!("{start} {his_words}{}", tone.note(his_words, &receivers, before.first().map(String::as_str)))
    };
    behind_the_talk(&talk_prefix(digest, call, active_projects, tone), talk, last)
}

/// What a turn and a try before it are compared by: all of the prompt byte for byte, but his words in it as words.
/// Heard once more they come with another comma or question mark, and the model was asked the same thing twice for
/// it, 480 ms.
pub(super) fn question_of(body: &Value, his_words: &str) -> String {
    let (mut question, last) = (body.clone(), body["messages"].as_array().map_or(0, Vec::len).saturating_sub(1));
    let as_words = body["messages"][last]["content"].as_str().and_then(|text| {
        let (start, said) = text.rsplit_once(HIS_WORDS)?;
        Some(format!("{start}{HIS_WORDS} {}\n{}", words_alone(his_words), said.strip_prefix(' ')?.strip_prefix(his_words)?))
    });
    if let Some(as_words) = as_words {
        question["messages"][last]["content"] = json!(as_words);
    }
    question.to_string()
}

/// Without case, spaces and the marks around a word. A mark inside one stays, and so do a sign and a unit: 1.5 is not 15.
fn words_alone(text: &str) -> String {
    const OPEN: &[char] = &['"', '“', '(', '…', '—'];
    const CLOSE: &[char] = &['.', ',', ';', ':', '!', '?', '"', '”', ')', '…', '—'];
    let words = text.split_whitespace().map(|word| word.trim_start_matches(OPEN).trim_end_matches(CLOSE).to_lowercase());
    words.filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
}

/// What every prompt of a call begins with, in the words the last warm-up sent.
pub(super) fn talk_prefix(digest: &LiveDigest, call: &CallSheetStore, active_projects: &[String], tone: Tone) -> String {
    call.told_status().unwrap_or(digest).format_talk_system_prefix(&call.rules(), tone, call.earlier_calls_text(), active_projects)
}

/// Every ask of a call goes behind the same talk: one without it made the model read all of the talk again for the next.
pub(super) fn behind_the_talk(system_prefix: &str, talk: Vec<(String, String)>, last: String) -> Vec<Value> {
    let mut messages = vec![json!({"role": "system", "content": system_prefix})];
    messages.extend(talk.into_iter().chain([("user".to_owned(), last)]).map(|(role, text)| json!({"role": role, "content": text})));
    messages
}

/// Build a non-thinking OpenAI chat completion request body that suppresses reasoning tokens
/// across `xe-serve` (Qwen4), `llama.cpp`, `vLLM`, and OpenAI-compatible servers.
pub(super) fn no_think_chat_body(model: &str, max_tokens: usize, messages: Vec<Value>) -> Value {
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

pub(super) const WHOLE_RULE: &str = "A person speaks to a voice assistant and has just paused. Below is what was heard so far. Is it a whole sentence or question that can be answered as it stands, or does it break off in the middle? An end such as \"and all that\", \"or whatever\", \"for me\", \"right now\" or \"what that is\" is whole; a start such as \"I would like to know who\" or \"I want to talk about\" is broken. If in doubt: broken. Answer with one word: whole or broken.";

/// Of 24 made faults and wishes it found 23, and of 24 remarks with the same words ("wrong", "we should", "make
/// sure") it took none for one.
pub(super) const WORK_RULE: &str = "The owner of a team of software agents speaks with his voice assistant on the phone. What do his words ask for, taken as a whole?\nwork: he tells of something that is broken or annoying now, or wants something made, changed, stopped, tested or taken care of by somebody.\nask: he wants to know or hear something: how it stands, why it is so, what was done.\ntalk: he praises, thanks, tells, thinks aloud, says that something is good now, or his sentence breaks off before it says what is wanted.\nWords like wrong, broken, want, should or make sure decide nothing by themselves. Answer with one word: work, ask or talk.";

/// Of 30 made long talks with one sentence of work it named a sentence in all, and in 11 of 30 without one too:
/// [`WORK_RULE`] has the last word on the sentence it names.
pub(super) const WHICH_RULE: &str = "The owner of a team of software agents speaks with his voice assistant on the phone. His sentences are numbered. Which of them asks for work?\nwork: he tells of something that is broken or annoying now, or wants something made, changed, stopped, tested or taken care of by somebody.\nno work: he wants to know how it stands, praises, thanks, tells of the past, thinks aloud, says that something is good now.\nWords like wrong, broken, want, should or make sure decide nothing by themselves. Answer with the number of the first sentence that asks for work, or 0 when none does.";

/// Of 59 made sentences to her and the 37 of a kept call it took none for words to others, of 42 to others it found
/// 37.
pub(super) const NEAR_RULE: &str = "A man is on a phone call with a machine that can only talk: it tells him about his work, answers questions and passes his orders on. The call stays open while he lives his day, so the phone also hears what he says to people and animals near him. Say to whom the words are said.\nother: words that only somebody standing near him can be meant by: he names or pets them, hands them something, orders food or pays, sends them to do something with their hands or body, or speaks of their shoes, food, room, car or family.\nmachine: everything else: questions, remarks on what the machine said or how it sounds, talk about his own day, work, greetings. When in doubt: machine.\nAnswer with one word: other or machine.";

pub(super) fn call_chat_completion(endpoint: &str, headers: &[(String, String)], body: &Value, timeout: Duration) -> Option<String> {
    let reply = fleetd_infra::http::post_reply(endpoint, &body.to_string(), headers, timeout).ok()?;
    let parsed: Value = serde_json::from_slice(&reply.body).ok()?;
    parsed
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?
        .as_str()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::briefing::LiveBriefing;
    use crate::voice::call_record::{ItemState, TurnSource};

    // danger: reached-people: a question waits seconds for a status read again, or is answered from one that no longer holds
    #[test]
    fn the_status_stays_where_it_was_read_and_only_what_changed_is_told_again() {
        let root = std::env::temp_dir().join(format!("fleetd-console-told-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut call = CallSheetStore::open(&root);
        call.ensure_active(false);
        let status = |now: &str, landed: &str, s: u64| LiveDigest {
            loop_now: now.to_owned(), made_ms: s * 1000,
            briefing: LiveBriefing { project_headlines: vec!["the harbor stands as it stood. ".repeat(25)], landings: vec![landed.to_owned()], waiting: Some(Vec::new()), ..Default::default() },
            ..Default::default()
        };
        let ask = |call: &CallSheetStore, digest: &LiveDigest, words: &str| {
            let messages = talk_messages(digest, call, &[], Some("new"), Tone::default(), words);
            messages.iter().map(|m| m["content"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        let first = status("old", "3 landed", 1000);
        call.tell(&first);
        let warm = ask(&call, &first, "");
        assert!(warm[1].contains("3 landed") && warm.len() == 3 && !warm[2].contains("old"), "the whole status once: {warm:?}");
        let asked = ask(&call, &status("new", "4 landed", 1100), "And now?");
        assert_eq!(asked[..2], warm[..2]);
        assert!(asked[2].contains("not what stands above:\nLoop NOW: new\n") && !asked[2].contains("landed"), "{}", asked[2]);
        // The next warm-up: what the model has read stands unchanged, his words and her answer behind it, then the change.
        call.record_owner_turn("u1", "And now?", TurnSource::Page);
        call.record_front_row("r1", "u1", "It is new.");
        let item = call.add_item("Are the kettles fine?", "looked said kettles", "", "u1", None);
        call.finish_item(item, ItemState::Back, Some(&format!("{}Nobody mentioned kettles.", crate::voice::lookups::READY)), "chat");
        call.tell(&status("new", "4 landed", 1100));
        let next = ask(&call, &status("new", "4 landed", 1100), "");
        assert_eq!(next[..2], warm[..2]);
        assert!(next[2..4] == ["And now?", "It is new."] && next[4].contains("Loop NOW: new") && next[4].contains("Nobody mentioned kettles."), "{next:?}");
        assert!(!next.concat().contains("Answer with this"), "an order for one answer is none for the next");
        // Nothing changed: nothing is told, and an item told before is named by its new state alone.
        call.mark_item_told(item);
        call.tell(&status("new", "5 landed", 1179));
        let same = ask(&call, &status("new", "5 landed", 1179), "");
        assert_eq!(same[..5], next[..5]);
        assert!(same.len() == 7 && same[5].ends_with(&format!("{item}. TOLD now")), "{same:?}");
        call.tell(&status("new", "6 landed", 1180));
        assert!(ask(&call, &first, "")[6].contains("Landings on main, the whole list now:\n- 6 landed\n"), "after three minutes");
        // Changes without a word of his do not pile up: once they are longer than all of it, all of it is told anew.
        let most = (0..60).map(|n| {
            let now = status(&format!("news {n} {}", "and more ".repeat(9)), "6 landed", 1181);
            call.tell(&now);
            ask(&call, &now, "").iter().filter(|text| text.contains("news ")).count()
        }).max();
        assert!(most < Some(15), "{most:?}");
        assert!(ask(&call, &status("last", "6 landed", 1181), "And now?").last().unwrap().contains("Loop NOW: last\n"));
        // Another call hears all of it again.
        call.end_call();
        call.ensure_active(true);
        assert!(call.told_status().is_none());
        let tasks = |open: &[&str]| LiveDigest { briefing: LiveBriefing { top_p0_tasks: open.iter().map(|task| task.to_string()).collect(), ..Default::default() }, ..Default::default() };
        let closed = |open: &[&str]| tasks(&["the mail stands", "the disk is full"]).changed_in(&tasks(open), false);
        assert!(closed(&["the disk is full"]).ends_with("\nTop P0 tasks, the whole list now:\n- the disk is full\n"), "a closed one is gone");
        assert!(closed(&[]).ends_with("\nTop P0 tasks, the whole list now:\n- nothing listed now\n"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn every_ask_turns_the_models_thinking_off() {
        let words = || vec![json!({"role": "user", "content": "status?"})];
        for body in [no_think_chat_body("qwen4-35b-a3b", 1, words()), talk_stream_body("qwen4-35b-a3b", TALK_MAX_TOKENS, words())] {
            assert_eq!(body["chat_template_kwargs"]["enable_thinking"], json!(false));
            assert_eq!(body["enable_thinking"], json!(false));
            assert_eq!(body["reasoning_effort"], json!("none"));
            assert_eq!(body["thinking_token_budget"], json!(0));
        }
    }
}
