//! The straight line to one agent: until he comes back, his words go to it and to nobody else.

use super::briefing::LiveDigest;
use super::call_record::Line;
use super::front::FrontRuntime;
use super::heard::NOTHING_SENT;
use super::his_words::{is_halt, is_hold_phrase, lead_in, takes_it_back, POLITE};
use super::names::{is_name_of, seats_by_sound};
use super::outgoing::{execute_talk_pass, resolve_talk_pass, HisWords, ResolvedRoute};
use super::parser::PassCmd;
use super::projects::spoken_seat_label;
use super::prompt::talk_prefix;
use super::say::{append_front_reply_or_dm, say_without_model};
use super::settings::FrontConfig;
use fleetd_chat::store::ChatStore;
use std::sync::atomic::Ordering;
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
    let words = |piece: &&str| crate::voice::text::normalize_sentence(piece);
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
pub(super) fn line_of(rt: &FrontRuntime, digest: &LiveDigest) -> Option<Line> {
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).line(&digest.ask_id, digest.via).cloned()
}

/// On the line "back to you", another agent's name and "stop" are never the rest of a half sentence: that one goes nowhere.
pub(super) fn ends_the_half(store: &ChatStore, words: &str, digest: &LiveDigest, cfg: &FrontConfig, rt: &FrontRuntime) -> bool {
    let Some(line) = line_of(rt, digest) else { return false };
    if !is_halt(words) && line_word(words, &[&line.seat, &line.label]).is_none() {
        return false;
    }
    let (lock, cv) = &rt.pending_cut[digest.via as usize];
    if lock.lock().unwrap_or_else(|e| e.into_inner()).remove(&digest.call).is_some() {
        cv.notify_all();
        let _ = append_front_reply_or_dm(store, &cfg.seat, &digest.ask_id, NOTHING_SENT);
    }
    true
}

/// He asks for an agent, or is on the line with one: his words go to it as "tell X ..." does, and no model is asked. -> what is
/// left for the voice to answer.
pub(super) fn straight_line(store: &ChatStore, owner_name: &str, words: String, digest: &LiveDigest, cfg: &FrontConfig, rt: &FrontRuntime, started: Instant) -> Option<String> {
    let line = line_of(rt, digest);
    let names: Vec<&str> = line.iter().flat_map(|l| [l.seat.as_str(), l.label.as_str()]).collect();
    let quiet = || rt.call.lock().unwrap_or_else(|e| e.into_inner()).mark_turn_quiet(&digest.ask_id);
    let say = |said: &str| {
        rt.turn_seq.fetch_add(1, Ordering::SeqCst);
        say_without_model(store, cfg, rt, digest, started, &words, said, "straight line");
        quiet();
    };
    let send = |line: &Line, words: &str, said: String| {
        let my_seq = rt.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (prefix, status) = {
            let call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
            (talk_prefix(digest, &call, &rt.names.get(store, &cfg.lead).spoken, cfg.tone), call.status_now(digest))
        };
        let his = HisWords { now: words.to_owned(), before: Vec::new(), fault: None, asked_back: None, beside: None, adds_to: None, via: digest.via, line: Some(line.clone()), to: None, back: false };
        let to = PassCmd { target: line.seat.clone(), reason: String::new() };
        execute_talk_pass(
            store, owner_name, &his, digest, cfg, rt, my_seq, started, &mut None, &[said], &prefix, &status, &to, &[], false, &mut Vec::new(), &[],
        );
    };
    let asked = line_word(&words, &names);
    let opened = match &asked {
        Some((LineWord::Get { name, sure }, ..)) => open_line(store, cfg, rt, digest, name, *sure),
        _ => None,
    };
    // In the middle, a "get me" that names nobody may mean a thing, as at either end.
    let torn = match &asked {
        Some((LineWord::Middle(word), ..)) => match &**word {
            LineWord::Get { name, sure } => open_line(store, cfg, rt, digest, name, *sure).map(|_| ("Nothing was sent. Please say that again, one thing at a time.", line.clone())),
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
                let back = crate::voice::text::normalize_sentence(&words).contains("back")
                    && matches!(line_word(&words, &["me"]), Some((LineWord::Leave, before, after)) if before.is_empty() && after.is_empty());
                if !back {
                    return Some(words);
                }
                say("You are with me.");
                return None;
            };
            rt.call.lock().unwrap_or_else(|e| e.into_inner()).record_owner_turn(&digest.ask_id, &words, digest.via);
            if is_hold_phrase(&words) {
                quiet();
            } else if is_halt(&words) || takes_it_back(&words) {
                let dropped = takes_it_back(&words) && rt.call.lock().unwrap_or_else(|e| e.into_inner()).close_out_for_change(&words).is_some();
                say(if dropped { "Dropped. Nothing new was sent." } else { "Nothing was sent." });
            } else {
                send(line, &words, "Sent.".to_owned());
            }
            return None;
        }
    };
    // The turn opens the call's sheet when it is the first one, and the line is kept there.
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).record_owner_turn(&digest.ask_id, &words, digest.via);
    rt.call.lock().unwrap_or_else(|e| e.into_inner()).set_line(next.clone());
    match (line.filter(|_| !before.is_empty()), next.filter(|_| !after.is_empty())) {
        (Some(old), _) => send(&old, &before, format!("Sent. {said}")),
        (None, Some(new)) => send(&new, &after, format!("{said} Sent.")),
        _ if !after.is_empty() => return Some(after),
        _ => say(&said),
    }
    None
}

/// The agent the name is, by the route it resolved to: a lead he got only because nobody has the name is none.
pub(super) fn agent_named(name: &str, route: &ResolvedRoute) -> Option<String> {
    let project = route.known_project.as_deref();
    let to_lead = |seat: &str| project.is_none() && route.lead.as_deref() == Some(seat);
    route.target.clone().filter(|seat| !route.fallback && (to_lead(seat) || is_name_of(name, &[seat, project.unwrap_or(seat)])))
}

/// The agent of that name on the line, and what he hears; `Err`: why nobody is. None: the words name nobody and may mean a thing.
fn open_line(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, digest: &LiveDigest, name: &str, sure: bool) -> Option<Result<(Line, String), String>> {
    let capital = |s: &str| s.chars().next().map(|c| c.to_uppercase().chain(s.chars().skip(1)).collect::<String>()).unwrap_or_default();
    let route = match resolve_talk_pass(store, cfg, digest, "", name) {
        Ok(ResolvedRoute { stand_in: Some(why), .. }) => return Some(Err(format!("{}.", capital(&why)))),
        Ok(route) => route,
        Err(why) => return Some(Err(format!("I can not get anybody just now: {why}."))),
    };
    let project = route.known_project.as_deref();
    let Some(seat) = agent_named(name, &route) else {
        let (roster, _) = fleetd_chat::roster::roster_checked(store);
        let seats: Vec<String> = roster.keys().filter(|s| !s.eq_ignore_ascii_case(&cfg.seat)).cloned().collect();
        let fit = seats_by_sound(name, &seats);
        let which = route.clarification.or_else(|| matches!(fit.len(), 2 | 3).then(|| format!("Did you mean {}?", fit.join(" or ").replace('-', " "))));
        return which.map(|which| format!("{which} Say 'get me' and the whole name.")).or_else(|| sure.then(|| format!("I know nobody named {name}."))).map(Err);
    };
    let label = match (project, spoken_seat_label(store, &cfg.lead, &seat)) {
        (_, label) if label == "The fleet lead" => label,
        (Some(project), _) => capital(project),
        (None, label) => capital(label.strip_prefix("The ").and_then(|l| l.strip_suffix(" lead")).unwrap_or(&label)),
    };
    // He asked for the agent by its own name: he hears that one, not its project's.
    let label = if is_name_of(name, &[&seat]) && !is_name_of(name, &[&label]) { capital(name) } else { label };
    if seat_rests(store, &seat) {
        return Some(Err(format!("{label} can not answer now.")));
    }
    let word = rt.lookups.agents.as_ref().and_then(|read| read()).and_then(|(seen, _)| seen.into_iter().find(|a| a.seat == seat)).map(|a| a.word.to_lowercase());
    let down = word.filter(|w| matches!(w.as_str(), "down" | "at rest" | "resting" | "asleep" | "stuck" | "walled")).map(|w| format!(", but it is {w} and may not answer soon"));
    let window = rt.call.lock().unwrap_or_else(|e| e.into_inner()).window_of(&digest.ask_id).cloned();
    let said = format!("{label} is on the line{}. Say 'back to you' to leave.", down.unwrap_or_default());
    Some(Ok((Line { seat, label, via: digest.via, window }, said)))
}

pub(super) fn seat_rests(store: &ChatStore, seat: &str) -> bool {
    fleetd_seats::wake::policy::rests(&fleetd_seats::wake::read::rest_record(store.fleet_global(), seat), fleetd_infra::time::now_epoch())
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
