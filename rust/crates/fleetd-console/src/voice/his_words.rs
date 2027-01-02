//! What his words ask for, by their form: an order, a question to somebody, a fault, a wish to be told later. What the code knows
//! here goes out whatever the model writes.

use super::heard::{is_hold_phrase, is_pure_small_talk, lead_in, takes_it_back};
use super::names::{compact_alnum, distinguishing_tokens};
use super::text::normalize_sentence;

/// Whose word a row is (Contract §0f). The model never decides it: a row goes out as his only when his own words of THIS
/// turn hold an order to hand on, an imperative with a receiver ([`hand_on`]). Everything else goes out as the voice's own
/// question that quotes him: a smaller claim, and nothing is lost. `Drop` sends nothing: small talk, "hold on", an order
/// he forbids ("don't tell the lead yet"), a question he drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassPolicy {
    OwnerPass,
    FrontQuestion,
    Drop,
}

/// `receivers`: the names of agents and projects, for "have X do"; the other forms need none.
pub(crate) fn classify_pass_policy(utterance: &str, receivers: &[String]) -> PassPolicy {
    if is_pure_small_talk(utterance) || is_hold_phrase(utterance) || takes_it_back(utterance) {
        return PassPolicy::Drop;
    }
    match hand_on(utterance, receivers) {
        HandOn::Order => return PassPolicy::OwnerPass,
        HandOn::Forbidden => return PassPolicy::Drop,
        HandOn::Question | HandOn::No => {}
    }
    if wants_it_shared(utterance) {
        return PassPolicy::OwnerPass;
    }
    const DROP_CUES: &[&str] = &[
        " never mind ",
        " nevermind ",
        " forget it ",
        " forget that ",
        " scratch that ",
        " drop that ",
        " drop it ",
        " leave it ",
        " cancel that ",
        " good boy ",
    ];
    let padded = format!(" {} ", normalize_sentence(utterance));
    if DROP_CUES.iter().any(|c| padded.contains(c)) {
        return PassPolicy::Drop;
    }
    PassPolicy::FrontQuestion
}

/// What his words of one turn say about handing something on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandOn {
    /// "tell X ...", "ask X to ...", "let X know ...", "pass that on to X", "have X do ...".
    Order,
    /// "ask X when ...": he wants a question asked.
    Question,
    /// "don't tell X".
    Forbidden,
    No,
}

fn wants_it_shared(utterance: &str) -> bool {
    // "Please have somebody look at the lamp list."
    if utterance.split_inclusive(['.', '?', '!', '\n']).any(|sentence| {
        let norm = normalize_sentence(sentence);
        let words: Vec<&str> = norm.split_whitespace().collect();
        let (at, polite) = lead_in(&words);
        let rest = &words[at..];
        // "I have someone at the door" and "I want someone here" are his life, not an order.
        let named = matches!(rest, ["have" | "get" | "want" | "need", "somebody" | "someone", _, ..] | ["i", "want" | "need", "somebody" | "someone", _, ..]);
        let work = rest.windows(2).any(|w| matches!(w, ["somebody" | "someone", "to"])) || rest.iter().any(|w| matches!(*w, "look" | "check" | "see" | "ask" | "tell" | "triage" | "handle" | "fix" | "find" | "read"));
        named && work && (polite || !sentence.trim_end().ends_with('?'))
    }) {
        return true;
    }
    let said = format!(" {} ", normalize_sentence(utterance));
    let has = |any: &[&str]| any.iter().any(|w| said.contains(w));
    // Asked whether it was done, nothing is to be done.
    !has(&[" did ", " has ", " have you ", " was ", " already ", " when ", " why "])
        && (has(&[" have the team ", " get the team to "]) || has(&[" share ", " pass this ", " pass that "]) && has(&[" with the lead", " with whoever ", " with the team ", " to the lead", " to the team "]))
}

/// Words that stand where a receiver would, and are none: "tell me", "tell if", "let us", "ask about".
const NO_RECEIVER: &[&str] = &[
    "me", "us", "you", "myself", "yourself", "ourselves", "if", "whether", "how", "what", "when", "why", "which", "where",
    "who", "whos", "from", "by", "about", "a", "an", "that", "this",
];

const PRONOUNS: &[&str] = &["him", "her", "them", "he", "she", "they"];

const ASKING_WORDS: &[&str] = &["if", "whether", "how", "what", "whats", "when", "why", "which", "where", "who", "whos", "whose"];

pub(crate) fn hand_on(utterance: &str, receivers: &[String]) -> HandOn { hand_on_by(utterance, receivers, true) }

/// He hands something to "him" and names nobody beside it: whom he means stands in what was said before. "Them all" is everybody.
pub(crate) fn hands_to_him(utterance: &str, receivers: &[String]) -> bool {
    let hands = |pronouns| matches!(hand_on_by(utterance, receivers, pronouns), HandOn::Order | HandOn::Question);
    hands(true) && !hands(false)
}

/// `pronouns`: whether "him" is a receiver too.
fn hand_on_by(utterance: &str, receivers: &[String], pronouns: bool) -> HandOn {
    let text: String = utterance.chars().filter(|c| !matches!(c, '\'' | '\u{2019}')).flat_map(char::to_lowercase).collect();
    let mut found = HandOn::No;
    for sentence in text.split_inclusive(['.', '?', '!', '\n']) {
        let ends_asking = sentence.trim_end().ends_with('?');
        let mut told_by_another = false;
        for clause in sentence.split([',', ';', ':', '"', '\u{201c}', '\u{201d}', '\u{2014}']) {
            let words: Vec<&str> = clause.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
            if words.is_empty() {
                continue;
            }
            match hand_on_clause(&words, ends_asking, receivers, pronouns) {
                HandOn::Order if !told_by_another => return HandOn::Order,
                HandOn::Question if !told_by_another && found == HandOn::No => found = HandOn::Question,
                HandOn::Forbidden => found = HandOn::Forbidden,
                _ => {}
            }
            // "He said, tell the lead to stop": the words after it are another's.
            const REPORTS: &[&str] = &["said", "says", "say", "told", "tells", "asked", "wrote", "writes", "goes"];
            told_by_another = words.iter().rev().take(2).any(|w| REPORTS.contains(w));
        }
    }
    found
}

fn hand_on_clause(words: &[&str], ends_asking: bool, receivers: &[String], pronouns: bool) -> HandOn {
    let (start, polite) = lead_in(words);
    let mut found = HandOn::No;
    for (i, verb) in words.iter().enumerate() {
        let handed = handed_on(verb, &words[i + 1..], receivers, pronouns);
        if handed == HandOn::No {
            continue;
        }
        if forbids(words, i) {
            found = HandOn::Forbidden;
            continue;
        }
        let before = &words[start.min(i)..i];
        let holds = |stop: &[&str]| before.iter().any(|w| stop.contains(w));
        let imperative = before.is_empty()
            || !not_his(before)
                && match words[i - 1] {
                    "so" => true,
                    // "He should fix it and tell the lead": the second verb has the first one's subject.
                    "and" | "then" | "also" | "just" | "please" | "now" => !holds(&[
                        "i", "you", "he", "she", "we", "they", "should", "will", "would", "could", "can", "might", "must", "did", "does", "do", "to",
                    ]),
                    _ => false,
                };
        // "Tell him to stop?" asks; "can you tell him to stop?" orders.
        if imperative && (polite || !ends_asking) {
            if handed == HandOn::Order {
                return HandOn::Order;
            }
            found = handed;
        }
    }
    found
}

/// "Don't tell", "do not even ask": the verb at `i` is what he does not want.
fn forbids(words: &[&str], i: usize) -> bool {
    let near = |back: usize| i.checked_sub(back).map_or("", |at| words[at]);
    let negated = |back: usize| matches!(near(back), "dont" | "never") || (near(back) == "not" && near(back + 1) == "do");
    negated(1) || (matches!(near(1), "please" | "ever" | "even" | "just") && negated(2))
}

/// By the words before the verb it is no order of his: "don't", "should I", "did you", "he said".
fn not_his(before: &[&str]) -> bool {
    before.iter().any(|w| ["dont", "not", "never", "didnt", "cant", "cannot", "couldnt", "wont", "wouldnt", "shouldnt"].contains(w))
        || before.windows(2).any(|w| matches!(w, ["should", "i" | "we"] | ["did" | "have" | "do", "you" | "he" | "she" | "we" | "they"] | ["i" | "you" | "he" | "she" | "they", "told" | "said" | "asked"]))
}

/// Whether `verb` with the words after it hands something to a named receiver.
fn handed_on(verb: &str, rest: &[&str], receivers: &[String], pronouns: bool) -> HandOn {
    let Some(first) = rest.first() else { return HandOn::No };
    let is_one = |who: &str| !NO_RECEIVER.contains(&who) && (pronouns || !PRONOUNS.contains(&who));
    let named = is_one(first) || rest.starts_with(&["them", "all"]);
    let soon = |word: &str, within: usize| rest.iter().take(within).skip(1).position(|w| *w == word).map(|at| at + 1);
    match verb {
        "tell" if named => HandOn::Order,
        "ask" if named => match soon("to", 9) {
            Some(to) if !rest[..to].iter().any(|w| ASKING_WORDS.contains(w)) => HandOn::Order,
            _ => HandOn::Question,
        },
        "let" if named && soon("know", 7).is_some() => HandOn::Order,
        "pass" | "relay" | "forward" | "send" => {
            let on = matches!(*first, "on" | "along") || matches!(*first, "it" | "this" | "that" | "these" | "those" | "them");
            let to = soon("to", 9).and_then(|to| rest.get(to + 1));
            if on && to.is_some_and(|who| is_one(who)) { HandOn::Order } else { HandOn::No }
        }
        "have" => {
            let Some(does) = named_receiver(rest, receivers).and_then(|n| rest.get(n)) else { return HandOn::No };
            // "have meadow and orchard landed anything", "have the lead's notes been read": a question about what was done.
            const NO_ORDER: &[&str] = &[
                "and", "or", "been", "had", "got", "gotten", "done", "gone", "made", "sent", "seen", "built", "left", "said", "given",
                "taken", "written", "shown", "found", "come", "become", "begun", "broken", "any", "anything", "a", "an", "the", "to",
                "on", "in", "at", "already", "ever", "yet", "not",
            ];
            let past = does.ends_with("ed") && !does.ends_with("eed") && !matches!(*does, "embed" | "shed");
            if past || NO_ORDER.contains(does) { HandOn::No } else { HandOn::Order }
        }
        _ => HandOn::No,
    }
}

/// Whom his sentence speaks of, wherever the name stands in it: "is the harbor agent still working".
pub(crate) fn named_in(utterance: &str, receivers: &[String]) -> Option<String> {
    all_named_in(utterance, receivers).into_iter().next()
}

/// All of them, in his order.
pub(crate) fn all_named_in(utterance: &str, receivers: &[String]) -> Vec<String> {
    let norm = normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let (mut at, mut named) = (0, Vec::new());
    while at < words.len() {
        let article = usize::from(matches!(words[at], "the" | "my" | "our"));
        let taken = named_receiver(&words[at..], receivers);
        named.extend(taken.map(|n| words[at + article..at + n].join(" ")));
        at += taken.unwrap_or(1);
    }
    named
}

/// Those of them his words hand something to: "tell the lead that worker one is stuck" only speaks of worker one.
pub(crate) fn handed_to(utterance: &str, receivers: &[String]) -> Vec<String> {
    let mut to = Vec::new();
    for sentence in utterance.split_inclusive(['.', '?', '!', '\n']) {
        let text = sentence.split([',', ';', ':']).map(normalize_sentence).collect::<Vec<_>>().join(" , ");
        let words: Vec<&str> = text.split_whitespace().collect();
        let mut handed = false;
        for at in 0..words.len() {
            let rest = &words[at + 1..];
            // "Tell the lead to stop and worker one to go on."
            if let Some(n) = named_receiver(rest, receivers).filter(|n| handed && words[at] == "and" && matches!(rest.get(*n), Some(&("to" | "too")))) {
                to.push(rest[..n].join(" "));
            }
            // "Ask the lead to tell worker one": that is the lead's to do.
            let begins = !handed || matches!(words[at - 1], "and" | "then" | "also" | "so" | ",");
            let after = match words[at] {
                _ if !begins || forbids(&words, at) => continue,
                verb if ASKS_SOMEBODY.iter().any(|two| *two == [verb, rest.first().copied().unwrap_or("")]) => 1,
                verb if handed_on(verb, rest, receivers, true) == HandOn::No => continue,
                "pass" | "relay" | "forward" | "send" => rest.iter().position(|w| *w == "to").map_or(rest.len(), |to| to + 1),
                _ => usize::from(rest.first() == Some(&"both")),
            };
            handed = true;
            let names = names_in_a_row(&rest[after..], receivers);
            // "Tell your gardeners to stop, and ask worker one": of the first one nothing is known here, so neither is who gets what.
            if names.is_empty() && !rest[after..].first().is_some_and(|w| PRONOUNS.contains(w)) {
                return names;
            }
            to.extend(names);
        }
    }
    to
}

/// "worker one", "worker one and the lead", "worker one, the mill and the lead"; "the lead, worker one is stuck" is no row: only "and" makes one.
fn names_in_a_row(words: &[&str], receivers: &[String]) -> Vec<String> {
    let (mut at, mut names, mut sure, mut and) = (0, Vec::new(), 0, true);
    loop {
        let rest = words.get(at..).unwrap_or_default();
        let him = rest.first().is_some_and(|w| PRONOUNS.contains(w));
        let taken = if him { Some(1) } else { named_receiver(rest, receivers) };
        let Some(n) = taken else { break };
        names.extend((!him).then(|| rest[..n].join(" ")));
        sure = if and { names.len() } else { sure };
        let comma = usize::from(rest.get(n) == Some(&","));
        and = matches!(rest.get(n + comma), Some(&("and" | "or")));
        at += n + comma + usize::from(and);
        if comma == 0 && !and {
            break;
        }
    }
    names.truncate(sure);
    names
}

/// Whom a sentence names first, with those in a row behind it: "it is sent to the lead, who tells worker one" says that the lead has it.
pub(super) fn first_named(sentence: &str, receivers: &[String]) -> Vec<String> {
    let text = sentence.split([',', ';', ':']).map(normalize_sentence).collect::<Vec<_>>().join(" , ");
    let words: Vec<&str> = text.split_whitespace().collect();
    (0..words.len()).find(|at| named_receiver(&words[*at..], receivers).is_some()).map(|at| names_in_a_row(&words[at..], receivers)).unwrap_or_default()
}

/// "Tell worker one and Bernard": the name beside a known one that nobody here has, as the microphone wrote it, with a capital. "Ember's
/// team" is no name.
pub(super) fn nobody_beside(utterance: &str, receivers: &[String]) -> Option<String> {
    let said: Vec<&str> = utterance.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric())).filter(|w| !w.is_empty()).collect();
    let low: Vec<String> = said.iter().map(|w| normalize_sentence(w)).collect();
    let low: Vec<&str> = low.iter().map(String::as_str).collect();
    let nobody = |at: usize| said.get(at).filter(|w| w.len() > 2 && !w.contains(['\'', '\u{2019}']) && w.starts_with(char::is_uppercase) && named_receiver(&low[at..], receivers).is_none());
    (1..low.len()).filter(|at| low[*at] == "and").find_map(|at| {
        let behind = || (0..at).any(|from| named_receiver(&low[from..at], receivers) == Some(at - from));
        let before = || at > 1 && matches!(low[at - 2], "tell" | "ask" | "let" | "have") && named_receiver(&low[at + 1..], receivers).is_some();
        nobody(at + 1).filter(|_| behind()).or_else(|| nobody(at - 1).filter(|_| before()))
    }).filter(|_| hand_on(utterance, receivers) != HandOn::No).map(|name| (*name).to_owned())
}

const ASKS_SOMEBODY: &[[&str; 2]] = &[["check", "with"], ["out", "from"], ["hear", "from"]];

/// "Check with the lead", "find out from worker one": an order to ask somebody that [`hand_on`] does not count as one.
pub(crate) fn wants_somebody_asked(utterance: &str, receivers: &[String]) -> bool {
    let norm = normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    ASKS_SOMEBODY.iter().any(|verb| {
        words.windows(2).enumerate().any(|(at, two)| two == verb.as_slice() && named_receiver(&words[at + 2..], receivers).is_some())
    })
}

/// "You should probably tell your gardeners to trim that": he has her tell somebody by a name nobody here has. -> what they are to do.
pub(crate) fn told_to_tell(utterance: &str, receivers: &[String]) -> Option<String> {
    let text: String = utterance.chars().filter(|c| !matches!(c, '\'' | '\u{2019}')).flat_map(char::to_lowercase).collect();
    text.split_inclusive(['.', '?', '!', '\n']).filter(|sentence| !sentence.trim_end().ends_with('?')).flat_map(|sentence| sentence.split([',', ';', ':'])).find_map(|clause| {
        let words: Vec<&str> = clause.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        (0..words.len()).find_map(|at| {
            let (before, rest) = (&words[..at], &words[at + 1..]);
            let hands = before.contains(&"you") && !not_his(before) && handed_on(words[at], rest, receivers, true) != HandOn::No && named_receiver(rest, receivers).is_none();
            hands.then(|| rest.iter().position(|w| *w == "to").map_or(rest, |to| &rest[to + 1..]).join(" "))
        })
    })
}

/// How many words at the start of `rest` name an agent, a project or a lead.
fn named_receiver(rest: &[&str], receivers: &[String]) -> Option<usize> {
    let article = usize::from(matches!(rest.first(), Some(&("the" | "my" | "our"))));
    let known = |words: &[&str]| {
        let said = words.concat();
        said.len() >= 3
            && receivers.iter().any(|r| {
                compact_alnum(r) == said
                    // "next" ends a successor seat's name and stands in "next week": alone it names nobody.
                || (words.len() == 1 && said.len() >= 4 && said != "next" && distinguishing_tokens(r).contains(&said))
                    || (words.len() >= 2 && {
                        let toks = distinguishing_tokens(r);
                        !toks.is_empty() && words.iter().all(|w| toks.iter().any(|t| t == w))
                    })
            })
    };
    (article + 1..=rest.len().min(article + 5)).rev().find(|&n| {
        let name = &rest[article..n];
        match name.split_last() {
            Some((&"lead", before)) => before.is_empty() || known(before),
            _ => known(name),
        }
    })
}

/// Words of his own life. A wish that holds one and names no agent or project wakes nobody. Any other is taken for work: of
/// 900 of his written wishes this list holds 3 back, a list of work words lost 233, and a lost order costs more than a wake.
const HIS_LIFE: &[&str] = &[
    "kitchen", "garden", "fence", "car", "tire", "bike", "garage", "roof", "heating", "thermostat", "lamp", "lights", "oven",
    "fridge", "cook", "cooking", "dinner", "lunch", "breakfast", "coffee", "groceries", "holiday", "vacation", "weather", "winter", "summer",
    "dentist", "doctor", "gym", "kids", "dog", "paint", "laundry", "movie", "curtains",
];

/// Fault E: whether he asks for something to be done ("make sure", "I want", "I need", "we should", "please"), so it never
/// vanishes into small talk. A remark ("we should paint the kitchen") is none.
pub(crate) fn looks_like_action_request(utterance: &str, receivers: &[String]) -> bool {
    let norm = normalize_sentence(utterance);
    if norm.is_empty() || is_pure_small_talk(utterance) || is_hold_phrase(utterance) {
        return false;
    }
    let padded = format!(" {norm} ").replace(" do i need ", " ").replace(" do i want ", " ");
    // Info-only questions like "I want to know what landed" are not action orders.
    if padded.contains(" i want to know ") || padded.contains(" i need to know ") {
        return false;
    }
    let holds = |cues: &[&str]| cues.iter().any(|c| padded.contains(c));
    if holds(&[" make sure ", " making sure ", " have them ", " i want you to ", " i need you to "]) {
        return true;
    }
    // "How is the kiln doing, please" asks, with a question mark of the speech engine's or without one.
    let please = norm.split_whitespace().count() >= 3
        && utterance.split_inclusive(['.', '!', '?']).any(|said| {
            let said_norm = normalize_sentence(said);
            format!(" {said_norm} ").contains(" please ") && !is_question(said) && !begins_with(&said_norm, &["tell me", "please tell me", "can you tell me", "could you tell me"])
        });
    let his_life = holds(&[" i want to talk ", " we should talk "]) || norm.split(' ').any(|w| holds_word(HIS_LIFE, w));
    (please || holds(&[" i want ", " i need ", " we should "])) && (!his_life || named_in(utterance, receivers).is_some())
}

/// "coffees" is "coffee" here.
fn holds_word(list: &[&str], word: &str) -> bool {
    list.contains(&word) || word.strip_suffix('s').is_some_and(|one| list.contains(&one))
}

/// His form alone says that the code answers, and no model is asked ahead: "tell him", or what he takes back.
pub(super) fn code_answers(words: &str, receivers: &[String]) -> bool {
    hands_to_him(words, receivers) || takes_it_back(words)
}

/// He asks her to do a thing: "..., please", "can you ..." (not to tell or say something), or a sentence that begins with
/// the verb ("tell" and "look" open what he says to others in the room, so they count only with the polite words).
pub(super) fn asks_her_to(utterance: &str) -> bool {
    let norm = normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let can = words.windows(2).position(|w| matches!(w[0], "can" | "could" | "will" | "would") && w[1] == "you");
    let tells = |at: usize| words.get(at + 2..).is_some_and(|rest| rest.iter().find(|w| **w != "please").is_some_and(|w| matches!(*w, "tell" | "say" | "hear" | "explain" | "repeat")));
    match can {
        Some(at) => !tells(at),
        None => {
            words.len() >= 3
                && !utterance.trim_end().ends_with('?')
                && (words.contains(&"please")
                    || matches!(words[0], "turn" | "switch" | "open" | "close" | "set" | "stop" | "start" | "show" | "give" | "read" | "check" | "find" | "play"))
        }
    }
}

/// A question mark, or the words a question begins with where the speech engine set none.
pub(super) fn is_question(utterance: &str) -> bool {
    const STARTS: &[&str] = &["what", "whats", "which", "who", "whos", "where", "wheres", "why", "how", "hows", "is", "are", "was", "were", "does", "did"];
    utterance.contains('?') || begins_with(&normalize_sentence(utterance), STARTS)
}

pub(super) fn begins_with(norm: &str, starts: &[&str]) -> bool {
    starts.iter().any(|s| norm.strip_prefix(s).is_some_and(|rest| rest.starts_with(' ') && !rest.starts_with(" i ")))
}

/// Item (5): explicit consent word allowing `@ask` on a short reply like "yes, go ahead".
pub(super) fn has_consent_word(utterance: &str) -> bool {
    let padded = format!(" {} ", normalize_sentence(utterance));
    [" yes ", " yeah ", " yep ", " sure ", " please ", " go ahead "]
        .iter()
        .any(|w| padded.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::her_words::promises_later;

    // danger: reached-people: what he only tells of his life goes out in his name, or a wish for the voice to nobody
    #[test]
    fn what_he_wants_shared_and_a_wish_for_the_voice_are_each_known() {
        for asked in ["Did you share that with the lead?", "Have you shared this with the team already?", "Did you have the team look at it?"] {
            assert!(classify_pass_policy(asked, &[]) != PassPolicy::OwnerPass, "{asked}");
        }
        assert!(classify_pass_policy("Could you have the team look at it?", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Please have somebody look at the lamp list.", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("It is empty. Can you get someone to look why that was?", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("I need someone to review the lamp list.", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Have someone from the team tested it?", &[]) != PassPolicy::OwnerPass && classify_pass_policy("Do we have somebody on the lander?", &[]) != PassPolicy::OwnerPass);
        // He waited two seconds more for an answer: a question with "please" was held like an order.
        for (words, work) in [("How is the kiln doing, please.", false), ("Tell me what the lander waits for, please.", false), ("Restart the kiln, please.", true), ("Is it down? Please restart it.", true)] {
            assert_eq!(looks_like_action_request(words, &[]), work, "{words}");
        }
        for his_life in ["I have someone at the door, one second.", "I have somebody coming over at six.", "I want someone at the door.", "I need someone here.", "I want someone here."] {
            assert!(classify_pass_policy(his_life, &[]) != PassPolicy::OwnerPass, "{his_life}");
        }
        assert!(classify_pass_policy("I think that is worth sharing. Have the team triage it.", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Good thing to share with whoever the lead is.", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Did the team share that?", &[]) != PassPolicy::OwnerPass);
    }

    // danger: reached-people: a row stands in his name that he did not order, and an agent acts on it
    #[test]
    fn only_an_order_of_his_goes_out_as_his_word() {
        let names: Vec<String> = ["fleet-demomc-expert", "worker-one", "harbor-neon", "orchard-inc", "orchard", "meadow"].map(str::to_owned).to_vec();
        let his = [
            "Tell the fleet lead the README has to be half as long.",
            "Tell the lead I want the README shorter.",
            "please let orchard know that friday is fine",
            "Let the lead know the build is green.",
            "ask neon to stop the tests",
            "Ask the lead to check the release queue.",
            "And ask the front person to widen the buttons.",
            "okay and pass that on to the lead",
            "Pass on to the lead that we should pause merges.",
            "Can you tell the lead to hold the release?",
            "I want you to tell harbor neon to stop.",
            "The readme is too long, so tell the lead to halve it.",
            "I think it is too long so tell the lead to halve it.",
            "Fix the lander and tell the lead.",
            "Go ahead and tell him to ship it.",
            "Never mind that. Tell the lead to ship.",
            "Please have worker one fix the flaky drain test.",
            "Have worker-one do a fresh run.",
            "Have the lead look at it.",
            "have neon rerun the drain test",
            "Tell the lead to forget it.",
            "Tell the lead never mind the release.",
        ];
        for words in his {
            assert_eq!(classify_pass_policy(words, &names), PassPolicy::OwnerPass, "{words}");
        }
        let not_his = [
            "Can you tell me how meadow is doing?",
            "Tell me everything.",
            "tell me about the lead",
            "I can't tell.",
            "I can\u{2019}t tell the lead from the seat.",
            "Did you tell him?",
            "Should I tell him to stop?",
            "I told the lead to ship it.",
            "I already told him, tell the lead to stop was what he said.",
            "He said tell the lead to stop.",
            "He said, tell the lead to stop.",
            "Did he ask you to stop the tests?",
            "He said pass on that.",
            "I'll pass on that.",
            "Tell him to stop?",
            "Can you tell if the tests are green?",
            "Let me know when it's done.",
            "let us know when it is out",
            "Ask me later.",
            "I would ask the lead if I knew his name.",
            "Tell me what the lead said.",
            "We need to tell the lead to stop at some point",
            "When I said tell the lead to stop I was joking.",
            "Ask the lead when the next release comes out.",
            "Ask the lead what to do.",
            "have meadow and orchard landed anything",
            "Have a look at the lander.",
            "Do we have the lead on the line?",
            "Have you told the lead?",
            "He should fix it and tell the lead.",
            "Don't forget to tell the lead.",
            "Actually, instead of release timing, check what is open.",
            "The voice line is too quiet.",
        ];
        for words in not_his {
            assert_eq!(classify_pass_policy(words, &names), PassPolicy::FrontQuestion, "{words}");
        }
        let nobodys = [
            "Don't tell the lead yet.",
            "Please don\u{2019}t tell the lead to stop.",
            "do not let the lead know",
            "Never ask worker one to deploy.",
            "Never mind that question, drop it.",
            "No, leave it! Drop it. Good boy.",
            "Don\u{2019}t ask the lead.",
            "Tell the lead to stop the tests. No, wait, never mind.",
            "Ask neon to rerun the drain test, actually forget it",
            "Tell the lead to hold the release. Scratch that, please.",
            "Hey, can you hear me?",
            "Hold on.",
        ];
        for words in nobodys {
            assert_eq!(classify_pass_policy(words, &names), PassPolicy::Drop, "{words}");
        }
        for words in ["Tell him we are nearly there.", "Okay, let them know.", "Tell her that Friday is fine.", "Pass that on to them.", "Ask him when he is coming.", "Ask him to tell the lead."] {
            assert!(hands_to_him(words, &names), "{words}");
        }
        for words in ["Tell the lead he is late.", "Tell them all to stop.", "Tell everybody we ship.", "Pass them on to the lead.", "Tell the lead, and tell him to hurry.", "Did you tell him?", "Don't tell him."] {
            assert!(!hands_to_him(words, &names), "{words}");
        }
        assert_eq!(hand_on("Ask the lead when the next release comes out.", &names), HandOn::Question);
        for words in ["Hold on.", "okay, hold on a second", "Hold on, let me cross the street."] {
            assert!(is_hold_phrase(words), "{words}");
        }
        for words in ["Hold on that release.", "Hold on, what did the lead say?"] {
            assert!(!is_hold_phrase(words), "{words}");
        }
    }

    // danger: reached-people: he is told he will be reminded and nobody reminds him
    #[test]
    fn a_promise_of_hers_to_come_back_is_known() {
        for words in ["Sure, I can remind you tomorrow.", "Got it, I\u{2019}ll remind you.", "I'll let you know.", "I'll keep an eye on it.", "I will tell you when it's done.", "I'll keep track of the list for tomorrow.", "I'll keep that in mind.", "I will keep it in mind."] {
            assert!(promises_later(words), "{words}");
        }
        assert!(!promises_later("I can not remind you.") && !promises_later("Shall the lead remind you?"));
    }
}
