//! The straight line to one agent: until he comes back, his words go to it and to nobody else.

use super::after_call::pacific_clock;
use super::answers::{watch, LineNotice};
use super::call_record::{now_epoch_ms, Line, TurnSource};
use super::front::FrontRuntime;
use super::heard::{is_halt, is_hold_phrase, is_pure_small_talk, lead_in, takes_it_back, CallKey, HisTurn, SaidNear, NOTHING_SENT, POLITE};
use super::his_words::named_in;
use super::names::is_name_of;
use super::outgoing::{addressee, send, As, HisWords, NoAgent};
use super::say::{append_front_reply_or_dm, append_front_say_id, call_mark};
use super::settings::FrontConfig;
use super::text::{normalize_sentence, single_line, split_sentences_for_dedup};
use super::turn::{stay_quiet, Turn};
use fleetd_chat::post::{dm, PostOptions};
use fleetd_chat::store::ChatStore;
use std::time::Instant;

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
    let words = |piece: &&str| normalize_sentence(piece);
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

/// The agent he is on a straight line with, for the words of this turn.
pub(super) fn line_of(rt: &FrontRuntime, his: &HisTurn) -> Option<Line> {
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).line(&his.ask_id, his.via).cloned()
}

/// On the line "back to you", another agent's name and "stop" are never the rest of a half sentence: that one goes nowhere.
pub(super) fn ends_the_half(store: &ChatStore, words: &str, his: &HisTurn, cfg: &FrontConfig, rt: &FrontRuntime) -> bool {
    let Some(line) = line_of(rt, his) else { return false };
    if !is_halt(words) && line_word(words, &[&line.seat, &line.label]).is_none() {
        return false;
    }
    let (lock, cv) = &rt.pending_cut[his.via as usize];
    if lock.lock().unwrap_or_else(|e| e.into_inner()).remove(&his.call).is_some() {
        cv.notify_all();
        let _ = append_front_reply_or_dm(store, &cfg.seat, &his.ask_id, NOTHING_SENT, &call_mark(rt, &his.call));
    }
    true
}

/// He asks for an agent, or is on the line with one: his words go to it as they are, and no model is asked. -> what is left for the
/// voice to answer.
pub(super) fn straight_line(turn: &Turn) -> Option<String> {
    let &Turn { store, cfg, rt, his, .. } = turn;
    let sheet = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let line = line_of(rt, his);
    let names: Vec<&str> = line.iter().flat_map(|l| [l.seat.as_str(), l.label.as_str()]).collect();
    let say = |said: &str| {
        turn.say(said, "straight line");
        sheet().mark_turn_quiet(&his.ask_id);
    };
    let give = |line: &Line, words: &str, said: String| {
        let on_line = addressee(store, cfg, &line.seat).ok().filter(|to| !to.rests && to.seat.eq_ignore_ascii_case(&line.seat));
        let Some(to) = on_line else {
            let mut said = format!("{} can not answer now, and nothing was sent.", line.label);
            if line_of(rt, his).as_ref() == Some(line) {
                sheet().set_line(None);
                said += " You are back with me.";
            }
            return turn.say(&said, "the agent on the line can not answer");
        };
        match send(turn, &HisWords::alone(&Turn { words, ..*turn }), &to, As::Line) {
            Ok(question) => {
                let epoch = sheet().line_epoch;
                turn.say(&said, "straight line");
                let notice = LineNotice { sent: Instant::now(), epoch, turn: his.ask_id.clone(), via: his.via };
                watch(store, cfg, rt, turn.owner_name, &to.room, question, Some(notice));
            }
            Err(why) => turn.say(&why, "straight line"),
        }
    };
    let asked = line_word(turn.words, &names);
    let opened = match &asked {
        Some((LineWord::Get { name, sure }, ..)) => open_line(store, cfg, rt, his, name, *sure),
        _ => None,
    };
    // In the middle, a "get me" that names nobody may mean a thing, as at either end.
    let torn = match &asked {
        Some((LineWord::Middle(word), ..)) => match &**word {
            LineWord::Get { name, sure } => open_line(store, cfg, rt, his, name, *sure).map(|_| ("Nothing was sent. Please say that again, one thing at a time.", line.clone())),
            _ => Some(("You are back with me. Nothing was sent. Please say the rest again, one thing at a time.", None)),
        },
        _ => None,
    };
    let (said, next, before, after) = match (asked, opened) {
        _ if torn.is_some() => torn.map(|(said, next)| (said.to_owned(), next, String::new(), String::new()))?,
        (Some((LineWord::Leave, before, after)), _) => ("You are back with me.".to_owned(), None, before, after),
        (Some((LineWord::Unasked, before, after)), _) => ("Nobody was called.".to_owned(), line.clone(), before, after),
        (Some((_, before, after)), Some(Ok((new, said)))) => (said, Some(new), before, after),
        (Some((_, before, after)), Some(Err(said))) => {
            let said = format!("{said} You are still with {}.", line.as_ref().map_or("me", |l| l.label.as_str()));
            (if after.is_empty() { said } else { format!("{said} Nothing was sent.") }, line.clone(), before, String::new())
        }
        _ => {
            let Some(line) = &line else {
                // With no line open "back to you" is the code's to answer: a model once made up a status for it.
                let back = normalize_sentence(turn.words).contains("back")
                    && matches!(line_word(turn.words, &["me"]), Some((LineWord::Leave, before, after)) if before.is_empty() && after.is_empty());
                if !back {
                    return Some(turn.words.to_owned());
                }
                say("You are with me.");
                return None;
            };
            sheet().record_owner_turn(&his.ask_id, turn.words, his.via);
            if is_halt(turn.words) || takes_it_back(turn.words) {
                let dropped = sheet().close_out_for_change(turn.words).is_some();
                say(if dropped { "Dropped. Nothing new was sent." } else { "Nothing was sent." });
                return None;
            }
            // An open line hears also what he says to a dog or a neighbour, right after a question of the agent too. A plain yes, words that
            // name the agent and those he typed or brought back are known to be for it.
            let question = sheet().last_spoken().and_then(|said| split_sentences_for_dedup(&said).pop()).filter(|last| last.ends_with('?'));
            let known = his.heard.is_none() || is_pure_small_talk(turn.words) || named_in(turn.words, &[line.seat.clone(), line.label.clone()]).is_some();
            if !known && SaidNear::ask(&rt.gate, cfg, turn.words, question.as_deref()).holds() {
                stay_quiet(turn, None, "quiet: not said to her");
            } else {
                give(line, turn.words, "Sent.".to_owned());
            }
            return None;
        }
    };
    // The turn opens the call's sheet when it is the first one, and the line is kept there.
    sheet().record_owner_turn(&his.ask_id, turn.words, his.via);
    sheet().set_line(next.clone());
    match (line.filter(|_| !before.is_empty()), next.filter(|_| !after.is_empty())) {
        (Some(old), _) => give(&old, &before, format!("Sent. {said}")),
        (None, Some(new)) => give(&new, &after, format!("{said} Sent.")),
        _ if !after.is_empty() => return Some(after),
        _ => say(&said),
    }
    None
}

/// The agent of that name on the line, and what he hears; `Err`: why nobody is. None: the words name nobody and may mean a thing.
fn open_line(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, his: &HisTurn, name: &str, sure: bool) -> Option<Result<(Line, String), String>> {
    let capital = |s: &str| s.chars().next().map(|c| c.to_uppercase().chain(s.chars().skip(1)).collect::<String>()).unwrap_or_default();
    let to = match addressee(store, cfg, name) {
        Ok(to) if to.rests => return Some(Err(format!("{} can not answer now.", capital(&to.label)))),
        Ok(to) => to,
        Err(NoAgent { unknown: true, .. }) if !sure => return None,
        Err(NoAgent { why, .. }) if why.ends_with('?') => return Some(Err(format!("{why} Say 'get me' and the whole name."))),
        Err(NoAgent { why, .. }) => return Some(Err(capital(&why))),
    };
    let label = match &to.project {
        _ if to.label == "The fleet lead" => to.label.clone(),
        // He asked for the agent by its own name: he hears that one, not its project's.
        Some(project) => capital(project),
        None if is_name_of(name, &[&to.seat]) => capital(name),
        None => capital(to.label.strip_prefix("The ").and_then(|l| l.strip_suffix(" lead")).unwrap_or(&to.label)),
    };
    let word = rt.lookups.agents.as_ref().and_then(|read| read()).and_then(|(seen, _)| seen.into_iter().find(|a| a.seat == to.seat)).map(|a| a.word.to_lowercase());
    let down = word.filter(|w| matches!(w.as_str(), "down" | "at rest" | "resting" | "asleep" | "stuck" | "walled")).map(|w| format!(", but it is {w} and may not answer soon"));
    let window = rt.call.lock().unwrap_or_else(|e| e.into_inner()).window_of(&his.ask_id).cloned();
    let said = format!("{label} is on the line{}. Say 'back to you' to leave.", down.unwrap_or_default());
    Some(Ok((Line { seat: to.seat, label, via: his.via, window, since_ms: 0 }, said)))
}

/// The call he began in `seat`'s own chat opens with that agent on the line, as after "get me" it. The row that says so stands
/// on no sheet: a call he then says nothing in leaves none.
pub(super) fn begin_with(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, call: CallKey, window: String, seat: &str) {
    let his = HisTurn { via: TurnSource::Phone, call, ..Default::default() };
    let name = seat.replace('-', " ");
    let said = match open_line(store, cfg, rt, &his, &name, true) {
        Some(Ok((line, said))) if line.seat == seat => {
            let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
            call.go_on();
            call.ensure_active(false);
            call.set_line(Some(Line { window: Some(window), since_ms: now_epoch_ms(), ..line }));
            said
        }
        Some(Err(why)) => format!("{why} You are with me."),
        _ => format!("I can not get {name} just now. You are with me."),
    };
    if let Err(e) = append_front_say_id(store, &cfg.seat, &said, &call_mark(rt, &his.call)) {
        eprintln!("fleetd-console: whom the call is with was not said: {e}");
    }
}

/// He rang the agent of `line` and hung up before any word of his went out: it has one row of it from the voice, which wakes nobody,
/// with `halves` of a sentence as he said them. -> whether it has them.
pub(super) fn rang_and_hung_up(store: &ChatStore, cfg: &FrontConfig, line: &Line, halves: &[String]) -> bool {
    let after = now_epoch_ms().saturating_sub(line.since_ms) / 1000;
    let said = if halves.is_empty() { "; nothing was said that I could pass on.".to_owned() } else { format!(", in the middle of a sentence: \"{}\"", single_line(&halves.join(" ").replace('@', ""))) };
    let text = format!("[FYI] voice-front: He rang you at {} PT and hung up after {after} seconds{said}", pacific_clock(line.since_ms));
    let opts = PostOptions { origin: Some(line.via.seat_origin().into()), ..Default::default() };
    dm(store, &line.seat, &cfg.seat, &text, &opts).inspect_err(|e| eprintln!("fleetd-console: {} was not told that he rang: {e}", line.seat)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
