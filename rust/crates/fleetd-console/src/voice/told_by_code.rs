//! What the code answers itself, with no model asked: how the projects are, and what landed.

use super::briefing::LiveDigest;
use super::call_sheet::CallSheetStore;
use super::her_words::{cut_report, MORE_LINE};
use super::his_words::{classify_pass_policy, hand_on, is_hold_phrase, is_pure_small_talk, lead_in, wants_telling, wants_the_rest, HandOn, PassPolicy, WORK_CUES};
use super::settings::FrontConfig;
use fleetd_chat::store::ChatStore;
use serde_json::Value;
use std::sync::Mutex;

/// He speaks of each of them.
const EVERY_PROJECT: &[&str] = &[
    " all projects ", " all the projects ", " all of the projects ", " all my projects ", " all active projects ", " every project ",
    " every active project ", " each project ", " each active project ",
];

/// He speaks of the projects, or of their leads all together; one lead is not all of them.
fn names_them(said: &str) -> bool {
    EVERY_PROJECT.iter().any(|w| said.contains(w)) || [" projects ", " leads ", " each lead ", " every lead "].iter().any(|w| said.contains(w))
}

/// The words a plain question on the projects is made of, beside the ones that name them.
const PLAIN: &str = "a an the of for from on in at to with about across over since it is are was be i im me my we you our us all every each active \
    project projects status report how hows update updates news latest progress going doing where stand stands look looks one sentence line \
    happened landed overall things tell give say get hear want wanted would like hoping can could just so and hey ok okay please quick quickly \
    short out walking let know what whats saying word lead leads product meantime id now right today tonight yesterday morning night week day days hour hours last past twelve \
    work nights overnight";

/// "I meant only the active ones": the list again, without those that sleep.
fn asks_for_the_active_ones(said: &str) -> bool {
    said.contains(" active ")
        && [" meant ", " only ", " just "].iter().any(|w| said.contains(w))
        && [" ones ", " projects ", " leads "].iter().any(|w| said.contains(w))
        && only(said, "i meant mean only just the active ones projects leads my all of them not no sorry sleeping so and ok okay hey please")
}

/// A plain question on the projects or their leads: they are named, something is asked, and every other word is a plain
/// one; a name, a thing, "which" or "how many" leaves it to the model.
fn asks_of_the_projects(said: &str) -> bool {
    const ASKS: &[&str] = &[" status ", " report ", " how ", " hows ", " update ", " updates ", " news ", " latest ", " progress ", " going ", " doing ", " word ", " saying ", " where are we ", " where we are ", " one sentence ", " happened ", " landed "];
    // "Tell the lead how the projects are going" is about the one.
    names_them(said)
        && !said.contains(" the lead ")
        && ASKS.iter().any(|w| said.contains(w))
        && only(said, PLAIN)
}

/// "Status of all projects", "what landed", "the major things": not "what landed in X".
pub(super) fn asks_for_overall_report(utterance: &str) -> bool {
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    let has = |any: &[&str]| any.iter().any(|w| said.contains(w));
    let landed = [" what landed ", " whats landed ", " what has landed "].iter().any(|w| {
        // "in the last twelve hours" names a time, "in the lander" a project.
        said.split_once(w).is_some_and(|(_, rest)| rest.starts_with("in the last ") || rest.starts_with("in the past ") || !["in ", "on ", "for "].iter().any(|at| rest.starts_with(at)))
    });
    asks_of_the_projects(&said) || landed || has(&[" major things "])
}

/// Whether he asks to be told what landed, or for a status over all projects: the code says that answer itself. A word
/// that points back is a follow-up, and one of waiting or faults asks for something else: both stay the model's.
fn asks_to_be_told_landings(utterance: &str) -> bool {
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    let has = |any: &[&str]| any.iter().any(|w| said.contains(w));
    asks_for_overall_report(utterance)
        && has(&[" landed ", " status ", " report "])
        && !has(&[" those ", " these ", " them ", " more about ", " why ", " waiting ", " blocked ", " broken ", " open "])
}

/// Whether he asks how the projects are, and for nothing that was done or waits.
fn asks_how_the_projects_are(utterance: &str) -> bool {
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    // "A status update please" and no more: with no night, time, project or agent in it, it is the list.
    let bare = said.contains(" status update ") && only(&said, "a an the status update please give me can could you i want would like get have hey ok okay so just");
    bare || asks_if_all_were_covered(utterance) || asks_for_the_active_ones(&said) || asks_of_the_projects(&said) && ![" landed ", " happened "].iter().any(|w| said.contains(w))
}

/// "Did you cover all of the projects?": only the code knows which of them this call has named.
fn asks_if_all_were_covered(utterance: &str) -> bool {
    const ASKS: &[&str] = &[" cover ", " covered ", " include ", " included ", " mention ", " mentioned ", " miss ", " missed ", " leave ", " left ", " forget ", " forgot ", " was that all ", " is that all "];
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    (names_them(&said) || [" any project ", " a project ", " any lead "].iter().any(|w| said.contains(w)))
        && ASKS.iter().any(|w| said.contains(w))
        && only(&said, "a an the of all every each any active project projects lead leads did didnt do you have has was is that cover covered include included \
            mention mentioned miss missed leave left out forget forgot so and ok okay hey just")
}

/// "The rest", "the others", "the remaining ones" of the projects: those this call has not named.
fn asks_for_the_others(utterance: &str) -> bool {
    const OTHERS: &[&str] = &[" the rest ", " the others ", " the other ones ", " the other projects ", " the remaining "];
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    let has = |any: &[&str]| any.iter().any(|w| said.contains(w));
    // "The rest of the week" is no project.
    has(OTHERS) && (!said.contains(" rest of ") || has(&[" rest of them ", " rest of those ", " rest of the projects ", " rest of my projects ", " rest of the leads "]))
        && only(&said, &format!("{PLAIN} rest others other remaining ones them those as too also well more"))
}

/// Whether a sentence that stands beside his request asks for nothing: a plain statement about himself or the world. A
/// question, an order, a word of our work and the name of an agent or project each leave the whole message to the model.
fn asks_for_nothing(sentence: &str, receivers: &[String]) -> bool {
    if sentence.contains('?') || hand_on(sentence, receivers) != HandOn::No || wants_telling(sentence).is_some() {
        return false;
    }
    if is_pure_small_talk(sentence) {
        return true;
    }
    let norm = crate::voice::text::normalize_sentence(sentence);
    let words: Vec<&str> = norm.split_whitespace().collect();
    const STATES: &[&str] = &["i", "im", "ive", "we", "weve", "it", "its", "that", "thats", "the", "there", "theres", "my", "our", "this", "today", "yesterday", "last", "he", "she", "they"];
    const WANTS: &[&str] = &["want", "need", "should", "must", "wish", "please", "can", "could", "would", "will", "like", "wanted", "hoping", "let", "lets", "remind", "send", "give", "tell", "show", "get", "make", "wonder", "question", "know"];
    // "When" and "what" stand in statements too; a question has its mark or an asking word of those above.
    const IN_STATEMENTS: &[&str] = &["how", "what", "when", "where", "who", "why"];
    let spoken = format!(" {norm} ");
    words.get(lead_in(&words).0).is_none_or(|first| STATES.contains(first))
        && !words.iter().any(|w| WANTS.contains(w) || WORK_CUES.contains(w) && !IN_STATEMENTS.contains(w))
        && !receivers.iter().any(|name| spoken.contains(&format!(" {} ", crate::voice::text::normalize_sentence(name))))
}

/// His request for the projects: all he said, or the one sentence of it that asks, when the others ask for nothing.
fn request_for_the_projects(words: &str, receivers: &[String]) -> Option<String> {
    let asks = |s: &str| asks_how_the_projects_are(s) || asks_for_the_others(s);
    if asks(words) {
        return Some(words.to_owned());
    }
    let (mut asked, beside): (Vec<String>, Vec<String>) = crate::voice::text::split_sentences_for_dedup(words).into_iter().partition(|s| asks(s));
    if beside.iter().all(|s| asks_for_nothing(s, receivers)) {
        asked.pop()
    } else {
        None
    }
}

/// Every word of `said` is one of `plain` or a number.
fn only(said: &str, plain: &str) -> bool {
    said.split_whitespace().all(|w| plain.split_whitespace().any(|p| p == w) || w.chars().all(|c| c.is_ascii_digit()))
}

/// "Go on", and "yes" right after an answer that ended by offering it.
pub(super) fn goes_on(call: &CallSheetStore, words: &str) -> bool {
    wants_the_rest(words)
        || matches!(crate::voice::text::normalize_sentence(words).as_str(), "yes" | "yes please") && call.last_spoken().is_some_and(|said| said.ends_with(MORE_LINE))
}

/// An answer the code gives by itself: read now, one row for each part of `read`, and `rest` kept for "go on".
pub(super) struct Told {
    pub(super) what: &'static str,
    pub(super) answer: String,
    pub(super) read: Vec<String>,
    pub(super) rest: String,
}

impl Told {
    /// Projects, all of them in one go. Each is a row of its own, so that where he talks over her marks what he did not hear.
    pub(super) fn projects(lines: Vec<String>) -> Self {
        Told { what: "projects", answer: lines.join(" "), read: lines, rest: READ_TO_THE_END.to_owned() }
    }
}

/// How the projects are or what landed, when that is what these words of his ask for and nothing else is to be done with them.
/// `receivers`: the agents and projects he may name.
pub(super) fn told_by_code(
    store: &ChatStore, lookups: &crate::voice::lookups::VoiceLookups, call: &Mutex<CallSheetStore>, cfg: &FrontConfig, digest: &LiveDigest, words: &str, receivers: &[String],
) -> Option<Told> {
    let (request, landings) = (request_for_the_projects(words, receivers), asks_to_be_told_landings(words));
    if !(request.is_some() || landings) || is_hold_phrase(words) {
        return None;
    }
    if classify_pass_policy(words, receivers) != PassPolicy::FrontQuestion || hand_on(words, receivers) != HandOn::No {
        return None;
    }
    // "Only the active ones" with nothing named is about the projects when his sentence before it was.
    let said = format!(" {} ", crate::voice::text::normalize_sentence(request.as_deref().unwrap_or(words)));
    if asks_for_the_active_ones(&said) && !names_them(&said) {
        let before = call.lock().unwrap_or_else(|e| e.into_inner()).he_said_before(&digest.ask_id, digest.via);
        let of_them = |last: &String| asks_how_the_projects_are(last) || names_them(&format!(" {} ", crate::voice::text::normalize_sentence(last)));
        if !before.first().is_some_and(of_them) {
            return None;
        }
    }
    if let Some(told) = request.and_then(|request| told_projects(store, lookups, call, &request)) {
        return Some(told);
    }
    let answer = landings.then(|| crate::voice::landed::landed_answer(store, lookups, &cfg.lead, words)).flatten()?;
    let (read, rest) = cut_report(&answer);
    Some(Told { what: "landed", answer, read: vec![read], rest })
}

/// Each project's sentence, the newest first, all of them. A project whose lead never said anything sleeps and is left
/// out, unless he says "every" without "active". Asked for all of them, also those with open tasks and nobody to speak.
/// Asked for the others, or whether all were covered (then with the count): those this call has not named.
fn told_projects(store: &ChatStore, lookups: &crate::voice::lookups::VoiceLookups, call: &Mutex<CallSheetStore>, words: &str) -> Option<Told> {
    let said = crate::said::read(store).filter(|said| !said.rows.is_empty())?;
    let asked = format!(" {} ", crate::voice::text::normalize_sentence(words));
    let (covered, others) = (asks_if_all_were_covered(words), asks_for_the_others(words));
    let (mut rows, mut nobody) = (said.rows.clone(), Vec::new());
    let every = asked.contains(" every ") && !asked.contains(" active ");
    if !covered && !every && rows.iter().any(|r| !r["old"].is_null()) {
        rows.retain(|r| !r["old"].is_null());
    }
    // The command's list puts what is in the way first; a listener wants the newest.
    let age = |r: &Value| r["ts"].as_f64().filter(|_| !r["old"].is_null()).unwrap_or(f64::MIN);
    rows.sort_by(|a, b| age(b).total_cmp(&age(a)));
    if covered || others || EVERY_PROJECT.iter().any(|w| asked.contains(w)) {
        // fail-open-allow: with no task list the closing sentences are left out, the leads' own are told
        let tasks = lookups.tasks.as_ref().and_then(|read| read().ok()).unwrap_or_default();
        let open = |name: &String| {
            tasks.iter().any(|t| {
                let state = t["status"].as_str().or_else(|| t["state"].as_str()).unwrap_or("");
                t["project"].as_str() == Some(name.as_str()) && !matches!(state, "done" | "closed" | "abandoned" | "cancelled")
            })
        };
        nobody.extend(said.leadless.iter().filter(|name| open(name)).cloned());
    }
    let mut count = None;
    if covered || others {
        let names: Vec<&str> = rows.iter().filter_map(|r| r["project"].as_str()).chain(nobody.iter().map(String::as_str)).collect();
        let heard = call.lock().unwrap_or_else(|e| e.into_inner()).told_him();
        let named = crate::voice::projects::named_in_text(&names, &heard);
        let done: std::collections::HashSet<String> = names.iter().zip(&named).filter(|(_, named)| **named).map(|(name, _)| (*name).to_owned()).collect();
        let (total, left) = (names.len(), names.len() - done.len());
        let word = |n: usize| if n == 0 { "none".to_owned() } else { crate::said::in_words(n as u64) };
        // "The others" after nothing was named is about something else.
        if others && done.is_empty() && !names_them(&asked) {
            return None;
        }
        count = covered.then(|| match left {
            0 => format!("Yes, all {}.", word(total)),
            _ => format!("I have named {} so far, {} {} left.", word(done.len()), word(left), if left == 1 { "is" } else { "are" }),
        });
        rows.retain(|r| !done.contains(r["project"].as_str().unwrap_or("")));
        nobody.retain(|name| !done.contains(name));
    }
    let mut lines = crate::said::told(&rows);
    lines.extend(nobody.iter().map(|name| format!("{} has open tasks but nobody leading it.", crate::voice::projects::spoken_project_name(name))));
    if let Some(count) = count {
        match lines.first_mut() {
            Some(first) => *first = format!("{count} {first}"),
            None => lines.push(count),
        }
    }
    if others && lines.is_empty() {
        lines.push("You have had all of them.".to_owned());
    }
    Some(Told::projects(lines))
}

/// Kept as the rest once all was read: one more "go on" is then the code's to answer, not the model's.
pub(crate) const READ_TO_THE_END: &str = "\u{1e}";

#[cfg(test)]
mod tests {
    use super::*;

    // danger: reached-people: a plain question on the projects goes to the model, or wakes an agent
    #[test]
    fn the_projects_question_is_known_in_the_words_a_person_says() {
        const KNOWN: &[&str] = &[
            "how are the projects", "and how are the projects", "how is each project", "status projects", "so where are we with the projects",
            "give me one sentence for each project", "I'm out walking, tell me in short how it looks across all the projects",
            "could you please give us an update on every active project", "what's the latest news on my projects",
            "status update", "a status update please", "give me a status update", "Did you cover all of the active projects?", "have you included every project",
            "did you miss any projects", "did you leave any project out", "did you forget a project", "was that all of the projects", "did you mention all the projects",
            // The leads of all of them count like the projects, and a correction reads the list again.
            "give me a word from each lead", "an update from every lead please", "I would like a status from all the leads", "how are my leads doing",
            "can you get me a word from each of the product leads in the meantime", "what's the latest from the project leads", "I'd like a status update from each of the leads",
            "what are the leads saying", "did you miss any leads", "a short report from each project lead", "I meant only the active ones", "only the active projects", "just the active leads please",
        ];
        const NOT: &[&str] = &[
            "which projects are going well", "how many of the projects are doing fine", "how is the harbor project", "how is the projects page looking",
            "what landed across the projects", "how are the projects that are waiting", "are any of the projects blocked", "status of the broken projects",
            "how are the open tasks on the projects", "tell the lead how the projects are going", "the projects",
            "status update on the night", "give me a status update on harbor", "a status update from overnight", "what happened overnight",
            "which projects did you miss", "how many projects did you cover", "did you cover the harbor project", "did you miss any blocked projects",
            "did you cover all of it",
            // One lead, a lead with a name, an order and another thing stay the model's.
            "give me a word from the lead", "how is the harbor lead doing", "ask each of the leads for a status", "which leads are waiting", "only the active agents",
        ];
        assert_eq!(KNOWN.iter().filter(|w| !asks_how_the_projects_are(w)).collect::<Vec<_>>(), Vec::<&&str>::new(), "not known");
        assert_eq!(NOT.iter().filter(|w| asks_how_the_projects_are(w)).collect::<Vec<_>>(), Vec::<&&str>::new(), "wrongly known");
    }

    // danger: reached-people: an order or a question beside his request is swallowed by the list
    #[test]
    fn the_request_is_found_beside_words_that_ask_for_nothing_and_only_there() {
        let names = vec!["harbor".to_owned()];
        const KNOWN: &[&str] = &[
            "I am just back from the dentist. Could you give me the update of the night's work over all projects?",
            "Good morning. The kettle is on. How are the projects?",
            "It was cold when I woke up. Give me the updates of the other projects too.",
            "tell me the rest of them", "and the remaining ones please",
        ];
        const NOT: &[&str] = &[
            "Water the ferns. How are the projects?", "I want the lights fixed. How are the projects?", "I'd like the heating turned down. How are the projects?", "What is for dinner? How are the projects?",
            "The page is broken. How are the projects?", "I was thinking of harbor. How are the projects?", "Ask the lead for a plan. How are the projects?",
            "the rest of the week", "what did the others say about the harbor", "I need some rest",
        ];
        let known = |w: &&str| request_for_the_projects(w, &names).is_some();
        assert_eq!(KNOWN.iter().filter(|w| !known(w)).collect::<Vec<_>>(), Vec::<&&str>::new(), "not known");
        assert_eq!(NOT.iter().filter(|w| known(w)).collect::<Vec<_>>(), Vec::<&&str>::new(), "wrongly known");
    }
}
