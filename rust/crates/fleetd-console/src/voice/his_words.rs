//! What his words ask for, by their form: an order, a question, a hold, a fault, small talk.

use super::names::{compact_alnum, distinguishing_tokens};
use super::settings::FrontConfig;

/// With one of these it is no small talk, and what a microphone heard is about our work.
pub(crate) const WORK_CUES: &[&str] = &[
    "ask", "tell", "fix", "check", "pause", "stop", "start", "restart", "deploy", "release",
    "build", "merge", "land", "bug", "broken", "fail", "failed", "failing", "error", "quiet",
    "loud", "volume", "change", "update", "readme", "lead", "agent", "seat", "claude", "neon",
    "codex", "gemini", "task", "ticket", "queue", "why", "what", "how", "when", "who", "where",
    // What he wishes of our pages and programs without a name.
    "page", "screen", "button", "font", "site", "server", "slow", "test", "run", "code", "status", "report", "project",
];

/// Deterministic guard (Contract §5 & Fault #1 from 9:44 PM): pure greetings, thanks, or call
/// checks MUST NEVER wake an agent via `@pass`.
pub(crate) fn is_pure_small_talk(utterance: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    if norm.is_empty() {
        return true;
    }
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.len() > 14 {
        return false;
    }
    // Allow "can you hear me" / "how are you" even though they have "how" — handle explicitly first!
    const EXACT_SMALL_TALK: &[&str] = &[
        "hey can you hear me",
        "hi can you hear me",
        "hello can you hear me",
        "can you hear me",
        "testing can you hear me",
        "thanks thats all",
        "thanks that s all",
        "thank you thats all",
        "thank you that s all",
        "okay thanks",
        "ok thanks",
        "thanks",
        "thank you",
        "thanks bye",
        "bye",
        "goodbye",
        "see you",
        "talk later",
        "sounds good",
        "got it thanks",
        "got it",
        "hey",
        "hi",
        "hello",
        "good morning",
        "good evening",
        "good night",
        "how are you",
        "how are you doing",
        "hm you know i like how this is going",
        "i like how this is going",
    ];
    if EXACT_SMALL_TALK.contains(&norm.as_str()) {
        return true;
    }
    if words.iter().any(|w| WORK_CUES.contains(w)) {
        return false;
    }
    const SMALL_WORDS: &[&str] = &[
        "hey", "hi", "hello", "thanks", "thank", "you", "ok", "okay", "great", "awesome", "cool",
        "nice", "good", "all", "done", "bye", "goodbye", "hear", "me", "can", "that", "thats", "s",
        "is", "it", "for", "now", "alright", "sure", "yes", "yeah", "yep", "no", "nope", "got",
        "sounds", "like", "this", "going", "hm", "hmm", "well", "know", "i",
    ];
    words.iter().all(|w| SMALL_WORDS.contains(w))
}

/// True when the owner is unconditionally retracting or changing an earlier open question (Contract §0f).
/// `"instead of"` is NOT unconditional here: [`instead_of_about`] checks whether it actually names
/// the open question so an unrelated `"instead of"` never drops a lead's answer.
pub(crate) fn is_question_change_or_drop(utterance: &str) -> bool {
    let padded = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    const CUES: &[&str] = &[
        " never mind ",
        " nevermind ",
        " forget it ",
        " forget that ",
        " scratch that ",
        " drop that ",
        " drop it ",
        " cancel that ",
        " changed my mind ",
        " change that ",
        " change my question ",
        " skip that ",
        " no wait ",
        " i meant ",
    ];
    // Inside an order to somebody ("tell Monty to cancel that deploy") a cue is what he orders, unless it opens a clause.
    let order = hand_on(utterance, &[]) == HandOn::Order;
    let opens = |clause: &str| {
        let clause = crate::voice::text::normalize_sentence(clause);
        let words: Vec<&str> = clause.split_whitespace().collect();
        let led = [&words[..], &words[lead_in(&words).0..]].map(|w| format!(" {} ", w.join(" ")));
        CUES.iter().any(|c| led.iter().any(|l| l.starts_with(c)))
    };
    // "What is actually open?" changes no question; "actually, ask them about the harbor one" does.
    CUES.iter().any(|c| padded.contains(c)) && (!order || utterance.split(['.', ',', ';', '!', '?', '\u{2014}', '\n']).any(opens))
        || (padded.contains(" actually ") || (padded.contains(" instead ") && !padded.contains(" instead of ")))
            && hand_on(utterance, &[]) != HandOn::No
}

/// True when `utterance` contains the phrase `"instead of"`.
pub(crate) fn has_instead_of(utterance: &str) -> bool {
    format!(" {} ", crate::voice::text::normalize_sentence(utterance)).contains(" instead of ")
}

/// True when `"instead of ..."` in `utterance` actually refers to an open item (`item_about`, `item_what`),
/// either by naming a distinguishing topic word from that item or via a clause-leading anaphoric reference
/// (`"instead of that"`, `"instead of that question"`, `"instead of asking"`).
pub(crate) fn instead_of_about(utterance: &str, item_about: &str, item_what: &str) -> bool {
    // What he names stands in the same sentence, before its next comma or side clause.
    let said = utterance.split(['.', '?', '!']).map(str::to_lowercase).find(|s| has_instead_of(s)).unwrap_or_default();
    let Some((before, after)) = said.split_once("instead of ") else {
        return false;
    };
    let before = crate::voice::text::normalize_sentence(before);
    let after = crate::voice::text::normalize_sentence(after.split([',', ';', ':']).next().unwrap_or(""));
    const SIDE: &[&str] = &["for", "in", "on", "when", "because", "and", "so", "if", "while", "but", "then"];
    let after_words: Vec<&str> = after.split_whitespace().take(6).take_while(|w| !SIDE.contains(w)).collect();
    if after_words.is_empty() {
        return false;
    }
    let before_words: Vec<&str> = before.split_whitespace().collect();
    let clause_start = before_words.len() <= 2
        && before_words.iter().all(|w| matches!(*w, "actually" | "no" | "well" | "so" | "okay" | "ok" | "wait" | "and" | "but"));
    // "Fix it now instead of waiting for the review" is about the fix, not about what he asked.
    let asking = after_words.first() == Some(&"asking") && after_words[1..].iter().any(|w| matches!(*w, "him" | "her" | "them" | "that" | "lead"));
    if asking
        || (clause_start && matches!(after_words.first(), Some(&("asking" | "waiting" | "checking"))))
        || after_words.starts_with(&["that", "question"])
        || (clause_start && matches!(after_words.first(), Some(&("that" | "it" | "this"))))
    {
        return true;
    }
    const STOP: &[&str] = &[
        "that", "this", "these", "those", "with", "from", "about", "what", "when", "where", "which",
        "some", "more", "just", "have", "been", "will", "would", "could", "should", "they", "them",
        "their", "there", "then", "than", "into", "onto", "over", "also", "only", "very", "make",
        "made", "using", "used", "time", "timing", "lead", "asked", "seat", "check", "open",
        "passed", "fallback", "tell", "claude", "fleet",
    ];
    let item_norm = crate::voice::text::normalize_sentence(&format!("{item_about} {item_what}"));
    let item_tokens: Vec<&str> = item_norm
        .split_whitespace()
        .filter(|w| w.len() >= 4 && !STOP.contains(w))
        .collect();
    if item_tokens.is_empty() {
        return false;
    }
    after_words
        .iter()
        .filter(|w| w.len() >= 4 && !STOP.contains(w))
        .any(|aw| {
            item_tokens.iter().any(|iw| {
                *aw == *iw
                    || (aw.len().min(iw.len()) >= 5 && (aw.starts_with(*iw) || iw.starts_with(*aw)))
            })
        })
}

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
    let padded = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    if DROP_CUES.iter().any(|c| padded.contains(c)) {
        return PassPolicy::Drop;
    }
    PassPolicy::FrontQuestion
}

/// "Tell the lead to stop the tests. No, wait, never mind.": the last thing he says takes back what stood before it.
pub(crate) fn takes_it_back(utterance: &str) -> bool {
    let text = crate::voice::text::normalize_sentence(
        utterance
            .split(['.', ',', ';', '!', '?', '\u{2014}', '\n'])
            .rfind(|c| c.chars().any(char::is_alphanumeric) && !matches!(c.trim().to_ascii_lowercase().as_str(), "please" | "thanks" | "thank you"))
            .unwrap_or(""),
    );
    let words: Vec<&str> = text.split_whitespace().filter(|w| *w != "wait").collect();
    let last = words[lead_in(&words).0..].join(" ");
    let last = [" please", " for now", " then"].iter().find_map(|tail| last.strip_suffix(tail)).unwrap_or(&last);
    matches!(last, "never mind" | "nevermind" | "never mind that" | "forget it" | "forget that" | "scratch that" | "cancel that" | "dont send it" | "dont send that")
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
        let norm = crate::voice::text::normalize_sentence(sentence);
        let words: Vec<&str> = norm.split_whitespace().collect();
        let (at, polite) = lead_in(&words);
        let rest = &words[at..];
        // "I have someone at the door" and "I want someone here" are his life, not an order.
        let named = matches!(rest, ["have" | "get" | "want" | "need", "somebody" | "someone", _, ..] | ["i", "want" | "need", "somebody" | "someone", _, ..]);
        let work = rest.iter().any(|w| matches!(*w, "look" | "check" | "see" | "ask" | "tell" | "triage" | "handle" | "fix" | "find" | "read"));
        named && work && (polite || !sentence.trim_end().ends_with('?'))
    }) {
        return true;
    }
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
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
        let near = |back: usize| i.checked_sub(back).map_or("", |at| words[at]);
        let negated = |back: usize| matches!(near(back), "dont" | "never") || (near(back) == "not" && near(back + 1) == "do");
        if negated(1) || (matches!(near(1), "please" | "ever" | "even" | "just") && negated(2)) {
            found = HandOn::Forbidden;
            continue;
        }
        let before = &words[start.min(i)..i];
        let holds = |stop: &[&str]| before.iter().any(|w| stop.contains(w));
        let not_his = holds(&["dont", "not", "never", "didnt", "cant", "cannot", "couldnt", "wont", "wouldnt", "shouldnt"])
            || before.windows(2).any(|w| matches!(w, ["should", "i" | "we"] | ["did" | "have" | "do", "you" | "he" | "she" | "we" | "they"] | ["i" | "you" | "he" | "she" | "they", "told" | "said" | "asked"]));
        let imperative = before.is_empty()
            || !not_his
                && match near(1) {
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

/// How many words before the clause's own start only lead in to it, and whether they ask politely ("can you ...").
pub(super) fn lead_in(words: &[&str]) -> (usize, bool) {
    const PHRASES: &[(&[&str], bool)] = &[
        (&["i", "want", "you", "to"], true),
        (&["i", "need", "you", "to"], true),
        (&["i", "would", "like", "you", "to"], true),
        (&["id", "like", "you", "to"], true),
        (&["go", "ahead", "and"], false),
        (&["maybe", "you", "can"], true),
        (&["maybe", "you", "could"], true),
        (&["maybe", "you", "should"], true),
        (&["can", "you"], true),
        (&["could", "you"], true),
        (&["would", "you"], true),
        (&["will", "you"], true),
    ];
    const SINGLE: &[&str] = &[
        "please", "then", "and", "so", "okay", "ok", "now", "also", "just", "yes", "yeah", "yep", "no", "well", "hey", "hi",
        "alright", "right", "actually", "oh", "uh", "um", "first", "next", "lastly", "great", "good", "thanks", "cool", "sure",
        "perfect", "hmm", "maybe", "perhaps",
    ];
    let (mut at, mut polite) = (0, false);
    loop {
        if let Some((phrase, asks)) = PHRASES.iter().find(|(phrase, _)| words[at..].starts_with(phrase)) {
            at += phrase.len();
            polite |= asks;
        } else if words.get(at).is_some_and(|w| SINGLE.contains(w)) {
            at += 1;
        } else {
            return (at, polite);
        }
    }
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

/// Whom "ask X" names in his words, as he said it: "home lab claude", "the lead". A bare "him" is nobody here.
pub(crate) fn asked_whom(utterance: &str, receivers: &[String]) -> Option<String> {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    words.iter().enumerate().filter(|(_, w)| **w == "ask").find_map(|(at, _)| {
        let rest = &words[at + 1..];
        named_receiver(rest, receivers).map(|n| rest[..n].join(" "))
    })
}

/// Whom his sentence speaks of, wherever the name stands in it: "is the harbor agent still working".
pub(crate) fn named_in(utterance: &str, receivers: &[String]) -> Option<String> {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    (0..words.len()).find_map(|at| {
        let rest = &words[at..];
        let article = usize::from(matches!(rest.first(), Some(&("the" | "my" | "our"))));
        named_receiver(rest, receivers).map(|n| rest[article..n].join(" "))
    })
}

/// "Check with the lead", "find out from worker one": an order to ask somebody that [`hand_on`] does not count as one.
pub(crate) fn wants_somebody_asked(utterance: &str, receivers: &[String]) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    [["check", "with"], ["out", "from"], ["hear", "from"]].iter().any(|verb| {
        words.windows(2).enumerate().any(|(at, two)| two == verb.as_slice() && named_receiver(&words[at + 2..], receivers).is_some())
    })
}

/// Words that hand something on or point at it, and name no subject of their own.
const NO_SUBJECT: &[&str] = &[
    "the", "and", "you", "your", "youre", "can", "could", "will", "would", "should", "please", "maybe", "perhaps", "just", "also", "okay", "yes",
    "yeah", "yep", "sure", "well", "now", "then", "thanks", "thank", "good", "glad", "great", "right", "appropriate", "proper", "correct", "same",
    "both", "them", "that", "thats", "this", "those", "these", "him", "her", "his", "she", "they", "one", "ones", "about", "ask", "asking",
    "asked", "tell", "telling", "pass", "passing", "passed", "send", "sending", "sent", "forward", "triage", "report", "reported", "look",
    "looking", "check", "find", "figure", "out", "get", "give", "have", "has", "had", "was", "were", "are", "did", "does", "want", "wanted", "need",
    "like", "make", "making", "know", "understand", "issue", "issues", "problem", "problems", "bug", "bugs", "thing", "things", "fault", "faults",
    "question", "somebody", "someone", "person", "people", "team", "agent", "agents", "expert", "experts", "lead", "seat", "claude", "direct",
    "directly", "through", "with", "from", "for", "into", "exact", "exactly", "word", "words", "worker", "detail", "details", "whole", "full", "again",
    "instead", "really", "actually", "mean", "meant", "said", "say", "fix", "handle", "take", "care", "what", "who", "how", "why", "when", "not",
    "dont", "let", "lets", "here", "there", "all", "any",
];

/// Whether his words only point back ("yes, that", "ask him about it"): then what he said before is what he means.
pub(crate) fn points_back(utterance: &str, receivers: &[String]) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    // Whom he names is no subject.
    let norm = asked_whom(utterance, receivers).map_or_else(|| norm.clone(), |whom| norm.replacen(&whom, "", 1));
    let words: Vec<&str> = norm.split_whitespace().collect();
    let own = words.iter().filter(|w| w.len() > 2 && !NO_SUBJECT.contains(w)).count();
    own == 0 || (own == 1 && words.iter().any(|w| matches!(*w, "it" | "that" | "this" | "them" | "those" | "these" | "both" | "yes" | "yeah" | "yep")))
}

/// "That should be X", "not Y, X", "relay that to X": whom he names to get what he said before.
pub(crate) fn redirects_to(utterance: &str, receivers: &[String]) -> Option<String> {
    const CUES: &[&[&str]] = &[&["should", "be"], &["should", "go", "to"], &["should", "gone", "to"], &["should", "been"], &["meant", "for"], &["supposed", "to", "go", "to"]];
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().filter(|w| !matches!(*w, "really" | "actually" | "probably" | "have")).collect();
    let start = lead_in(&words).0;
    // Where a name may stand. "not Y, X": the one after Y, else Y is who should not have it.
    let after_not = (words.get(start) == Some(&"not")).then(|| named_receiver(&words[start + 1..], receivers)).flatten().map(|n| start + 1 + n);
    let after_cue = (0..words.len()).filter_map(|at| {
        let rest = &words[at..];
        let handed = matches!(rest, ["relay" | "pass" | "forward" | "send", "that" | "it" | "this", ..]);
        let to = handed.then(|| 2 + usize::from(matches!(rest.get(2), Some(&("on" | "along"))))).filter(|to| rest.get(*to) == Some(&"to"));
        CUES.iter().find(|cue| rest.starts_with(cue)).map(|cue| cue.len()).or_else(|| to.map(|to| to + 1)).map(|len| at + len)
    });
    after_cue.chain(after_not).find_map(|at| named_receiver(&words[at..], receivers).map(|n| words[at..at + n].join(" ")))
}

/// Whether he wants what he just told handed to somebody: "triage that", "are you passing them on?".
/// Plain status questions ("what did the expert say about that?", "did anyone fix that?") are NOT hand-on requests.
pub(crate) fn wants_it_handed_on(utterance: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let (start, polite) = lead_in(&words);
    let first = words.get(start).copied().unwrap_or("");
    let second = words.get(start + 1).copied().unwrap_or("");
    let hand_verb = |w: &str| {
        matches!(
            w,
            "triage" | "triaging" | "pass" | "passing" | "forward" | "forwarding" | "send" | "sending" | "report" | "reporting"
        )
    };
    let status_q = matches!(
        first,
        "what" | "who" | "when" | "why" | "how" | "where" | "which" | "is" | "was" | "were" | "has" | "have" | "does" | "do"
    ) || (matches!(first, "are" | "did") && !(second == "you" && words[start + 2..].iter().any(|w| hand_verb(w))));
    if !polite && status_q {
        return false;
    }
    words.iter().any(|w| hand_verb(w) || matches!(*w, "expert" | "experts" | "fix" | "handle"))
}

/// Whether he tells of something that is broken or odd. A question about one is none: that is looked up.
pub(crate) fn tells_a_fault(utterance: &str) -> bool {
    const PLAIN: &[&str] = &[
        " bug ", " glitch ", " broken ", " crashes ", " crashed ", " keeps crashing ", " doesnt work ", " does not work ", " isnt working ", " not working ",
        " stopped working ", " doesnt open ", " wont open ", " doesnt load ", " wont load ", " too quiet ", " too loud ", " very quiet ", " very low ", " too low ", " took me out of ", " cuts off ", " error message ",
    ];
    const ODD: &[&str] = &[" strange ", " weird ", " odd ", " wrong ", " annoying ", " seems off ", " is off "];
    const HAPPENS: &[&str] = &[
        " every time ", " each time ", " sometimes ", " keeps ", " always ", " when i ", " when it ", " when you ", " when your ", " when the ", " again ", " first ",
    ];
    const OVER: &[&str] = &[" is fixed ", " was fixed ", " got fixed ", " no longer ", " no bug ", " works now ", " working now "];
    const INDIRECT_Q: &[&str] = &[
        " i wonder ", " wondering ", " let me know if ", " let me know whether ", " see if ", " see whether ",
        " find out if ", " find out whether ", " check if ", " check whether ", " quick question ", " do you know ", " any idea ",
    ];
    if utterance.contains('?') {
        return false;
    }
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let start = lead_in(&words).0;
    let first = words.get(start).copied().unwrap_or("");
    let second = words.get(start + 1).copied().unwrap_or("");
    let when_q = first == "when"
        && matches!(
            second,
            "did" | "does" | "do" | "was" | "were" | "is" | "are" | "has" | "have" | "will" | "would" | "can" | "could" | "should"
        );
    let asks = matches!(
        first,
        "tell" | "did" | "does" | "do" | "is" | "are" | "was" | "were" | "has" | "have" | "will" | "would" | "can" | "could" | "should" | "may" | "might"
        | "any" | "give" | "show" | "explain" | "check" | "look"
    ) || when_q
        || (first != "when" && ASKING_WORDS.contains(&first));
    let padded = format!(" {norm} ");
    let holds = |any: &[&str]| any.iter().any(|w| padded.contains(w));
    !asks && !holds(INDIRECT_Q) && !holds(OVER) && (holds(PLAIN) || (holds(ODD) && holds(HAPPENS)))
}

/// Whether what the model wrote for an agent is about something he named: at least half of its own words are in his turns.
/// It once passed on a subject of its own instructions' example in the place of his.
pub(crate) fn is_his_subject(summary: &str, his: &[&str]) -> bool {
    let subject = |text: &str| -> Vec<String> {
        let norm = crate::voice::text::normalize_sentence(text);
        let words = norm.split_whitespace().filter(|w| w.chars().count() > 3 && !NO_SUBJECT.contains(w));
        // "crashes" and "crashed" are one word here.
        words.map(|w| w.chars().take(5).collect()).collect()
    };
    let (asked, said) = (subject(summary), his.iter().flat_map(|t| subject(t)).collect::<Vec<_>>());
    asked.iter().filter(|w| said.contains(*w)).count() * 2 >= asked.len()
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

/// True when the owner asked the voice to pause ("hold on", "one second", "hang on") so returning
/// answers wait until he speaks again (Contract §0e).
pub(crate) fn is_hold_phrase(utterance: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    const HOLDS: &[&str] = &[
        "hold on",
        "hold on a second",
        "hold on one second",
        "hold on a sec",
        "one second",
        "one sec",
        "just a second",
        "just a sec",
        "hang on",
        "hang on a second",
        "wait a second",
        "wait a sec",
        "give me a second",
        "give me a sec",
        "give me a moment",
        "one moment",
    ];
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = words[lead_in(&words).0..].join(" ");
    // "Hold on, let me cross the street" is one too; "hold on that release" and "hold on, what was that?" are not.
    HOLDS.iter().any(|hold| {
        said.strip_prefix(hold).is_some_and(|rest| {
            rest.is_empty() || [" please", " let me ", " im ", " i have to ", " i need to ", " i gotta "].iter().any(|go| rest.starts_with(go))
        })
    })
}

/// Detect a sentence cut off mid-thought (Contract §0e #4, Turn 15):
/// `"And just making sure any changes I'm requesting are being"`.
pub(crate) fn is_cut_sentence(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Explicit trailing punctuation that clearly indicates mid-thought.
    if trimmed.ends_with(',')
        || trimmed.ends_with(';')
        || trimmed.ends_with(':')
        || trimmed.ends_with('—')
        || trimmed.ends_with('-')
        || trimmed.ends_with("...")
    {
        return true;
    }
    let ends_terminal = trimmed.ends_with('.') || trimmed.ends_with('?') || trimmed.ends_with('!');
    // "... twelve hours or so" is an end, though it ends like half of one.
    let norm = format!(" {}", crate::voice::text::normalize_sentence(trimmed));
    if [" or so", " and so on", " and so forth", " or not", " or something"].iter().any(|end| norm.ends_with(end)) {
        return false;
    }
    let last_word = trimmed
        .trim_end_matches(|c: char| !c.is_alphanumeric() && c != '\'')
        .split_whitespace()
        .last()
        .unwrap_or("")
        .to_ascii_lowercase();
    if last_word.is_empty() {
        return false;
    }
    // Words that ALWAYS demand a following word even if STT appended a period.
    const STRICT_DANGLING: &[&str] = &[
        "being", "the", "a", "an", "and", "or", "but", "because", "of", "with", "my", "your",
        "our", "their", "into", "from", "which", "whether", "unless", "although", "while",
    ];
    if STRICT_DANGLING.contains(&last_word.as_str()) {
        return true;
    }
    if ends_terminal {
        return false;
    }
    // Unpunctuated utterance ending on a continuation / auxiliary / preposition word.
    const UNPUNCT_DANGLING: &[&str] = &[
        "are", "is", "was", "were", "be", "been", "am", "to", "that", "who", "in", "on", "for",
        "by", "about", "at", "as", "his", "her", "this", "these", "those", "have", "has", "had",
        "will", "would", "should", "could", "can", "may", "might", "must", "if", "when", "so",
        "just", "also", "still", "not", "very", "really", "trying", "getting", "making", "going",
        "asking", "telling", "wanting",
    ];
    UNPUNCT_DANGLING.contains(&last_word.as_str())
}

/// "Go on", "more, please": the rest of what he was just told, and nothing beside it.
pub(crate) fn wants_the_rest(utterance: &str) -> bool {
    const REST: &[&str] = &[
        "go on", "keep going", "continue", "more", "say more", "tell me more", "the rest", "tell me the rest", "give me the rest",
        "read the rest", "read on",
    ];
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = words[lead_in(&words).0..].join(" ");
    REST.contains(&said.strip_suffix(" please").unwrap_or(&said))
}

/// He asks for all of it ("tell me everything", a recap, "in detail"), so nothing of the answer is held back.
pub(super) fn wants_it_all(utterance: &str) -> bool {
    const ALL: &[&str] = &[
        " recap ", " catch me up ", " tell me everything ", " everything you know ", " everything you have ", " tell me more ", " in detail ",
        " in full ", " the details ", " all of it ", " the whole story ", " the whole thing ", " the whole list ", " full answer ", " full story ", " full report ", " walk me through ",
        " word for word ", " long version ",
    ];
    const SHORT: &[&str] = &[" dont ", " not ", " no recap ", " without ", " short ", " brief ", " briefly "];
    let norm = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    wants_the_rest(utterance) || (ALL.iter().any(|a| norm.contains(a)) && !SHORT.iter().any(|s| norm.contains(s)))
}

/// "Remind me to ...", "let me know when ...", "keep an eye on ...": he wants to be told later. `Some(true)`: reminded.
/// Not one that asks for something known: "remind me what ...", "tell me when it was".
pub(crate) fn wants_telling(utterance: &str) -> Option<bool> {
    const BEFORE: &[&str] = &["can you ", "could you ", "will you ", "would you ", "and ", "also "];
    const ASKS: &[&str] = &["what", "who", "where", "which", "how", "why", "whether", "if"];
    let known = |when: &str| {
        let words: Vec<&str> = when.split(' ').collect();
        matches!(words.first(), Some(&("is" | "are" | "will" | "does" | "do" | "can")))
            || matches!(words.last(), Some(&("is" | "are")))
            || words.iter().any(|w| matches!(*w, "was" | "were" | "did" | "had"))
    };
    if takes_it_back(utterance) {
        return None;
    }
    let clauses: Vec<String> = utterance.split(['.', ',', ';', '!', '?', '\u{2014}', '\n']).map(crate::voice::text::normalize_sentence).filter(|c| !c.is_empty()).collect();
    clauses.iter().enumerate().find_map(|(at, norm)| {
        let words: Vec<&str> = norm.split_whitespace().collect();
        let mut said = words[lead_in(&words).0..].join(" ");
        while let Some(rest) = BEFORE
            .iter()
            .find_map(|head| said.strip_prefix(head))
            .or_else(|| said.split_once(' ').filter(|(first, _)| POLITE.contains(first)).map(|(_, rest)| rest))
        {
            said = rest.to_owned();
        }
        // Hearing puts a mark where he only paused: "Could you remind me? To water the plants."
        if said == "remind me" {
            return clauses.get(at + 1).is_some_and(|next| next.starts_with("to ")).then_some(true);
        }
        if let Some(what) = said.strip_prefix("remind me ") {
            let what = what.strip_prefix("again ").unwrap_or(what);
            let what = what.strip_prefix("of ").unwrap_or(what);
            let asks = what.split(' ').next().is_some_and(|w| ASKS.contains(&w)) || what.strip_prefix("when ").is_some_and(known);
            return (!asks).then_some(true);
        }
        // "Tell me if ..." asks about now.
        const LATER: &[&str] = &["let me know when ", "let me know if ", "let me know once ", "let me know as soon as ", "tell me once ", "tell me as soon as "];
        if let Some(when) = LATER.iter().find_map(|head| said.strip_prefix(head)) {
            return (!known(when)).then_some(false);
        }
        // "Tell me when the train leaves" asks for a time; only what work of ours finishes or reports is waited for.
        const DONE: &[&str] = &[
            "done", "finished", "finishes", "ready", "complete", "completes", "completed", "lands", "landed", "passes", "passed", "fails", "failed",
            "ships", "shipped", "merged", "deployed", "released", "answers", "answered", "replies", "replied", "reports", "back", "green",
        ];
        if let Some(when) = said.strip_prefix("tell me when ") {
            return (!known(when) && when.split(' ').any(|w| DONE.contains(&w))).then_some(false);
        }
        let watched = said.strip_prefix("keep an eye on ").is_some()
            || said.strip_prefix("watch ").is_some_and(|rest| format!(" {rest} ").find(" for me ").is_some_and(|at| at > 0));
        watched.then_some(false)
    })
}

/// Beside a word for the line these carry nothing for anybody.
pub(super) const POLITE: &[&str] = &[
    "thanks", "thank", "you", "very", "much", "okay", "ok", "great", "cool", "good", "alright", "right", "well", "so", "now", "then", "please", "hey", "hi", "um", "uh", "perfect",
];

/// Whether he only says that what he said before was for her, whose seat is `her`.
pub(crate) fn says_it_was_for_her(utterance: &str, her: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split(' ').filter(|w| !her.split('-').any(|name| name.eq_ignore_ascii_case(w))).collect();
    let (leads, said) = words.split_at(lead_in(&words).0);
    match said.join(" ").as_str() {
        "i was talking to you" | "im talking to you" | "i meant you" | "that was for you" | "i was asking you" => true,
        said => said == "you" && leads.iter().any(|w| matches!(*w, "yes" | "yeah" | "yep")),
    }
}

/// Whether he only tells the voice to wait or to be quiet.
pub(crate) fn is_halt(utterance: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = &words[lead_in(&words).0..];
    said.iter().any(|w| matches!(*w, "wait" | "stop" | "quiet" | "enough" | "shh")) && said.iter().all(|w| matches!(*w, "wait" | "stop" | "quiet" | "enough" | "shh" | "be" | "it" | "that" | "talking" | "please" | "now" | "no" | "okay"))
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
    let norm = crate::voice::text::normalize_sentence(utterance);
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
    let please = padded.contains(" please ") && !utterance.trim().ends_with('?') && norm.split_whitespace().count() >= 3;
    let his_life = holds(&[" i want to talk ", " we should talk "]) || norm.split(' ').any(|w| holds_word(HIS_LIFE, w));
    (please || holds(&[" i want ", " i need ", " we should "])) && (!his_life || named_in(utterance, receivers).is_some())
}

/// "Two coffees, please.": no question, no "I want" or "we should", nobody named and no word of our work. He may be talking with
/// somebody beside the phone.
pub(super) fn may_be_to_others(utterance: &str, receivers: &[String]) -> bool {
    let bare = crate::voice::text::normalize_sentence(utterance).replace("please", "");
    !utterance.trim_end().ends_with('?') && !names_work(utterance, receivers) && !looks_like_action_request(&bare, receivers)
}

/// Words the quick model is asked about, whether they were said to her at all: no order, no name of ours, no word of our work.
pub(super) fn may_be_said_near(utterance: &str, receivers: &[String]) -> bool {
    !names_work(utterance, receivers) && classify_pass_policy(utterance, receivers) == PassPolicy::FrontQuestion && hand_on(utterance, receivers) == HandOn::No
        && !is_hold_phrase(utterance) && !is_halt(utterance) && !is_pure_small_talk(utterance) && !corrects_her(utterance)
}

fn names_work(utterance: &str, receivers: &[String]) -> bool {
    named_in(utterance, receivers).is_some() || crate::voice::text::normalize_sentence(utterance).split(' ').any(|w| holds_word(WORK_CUES, w))
}

/// "You sound far away.", "I said the red one.": words to somebody he speaks with. On her line that is she.
pub(super) fn speaks_to_her(utterance: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split(' ').collect();
    words.iter().any(|w| matches!(*w, "you" | "your" | "youre" | "youve" | "youll" | "youd" | "yourself"))
        || matches!(words[lead_in(&words).0..], ["i", "said" | "asked" | "meant", ..])
}

/// "coffees" is "coffee" here.
fn holds_word(list: &[&str], word: &str) -> bool {
    list.contains(&word) || word.strip_suffix('s').is_some_and(|one| list.contains(&one))
}

/// "Ask the team that builds you to change how you greet me": a wish about the voice itself. It is his order, and it goes to
/// whoever keeps the voice.
pub(super) fn wishes_for_the_voice(utterance: &str) -> bool {
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    let has = |any: &[&str]| any.iter().any(|w| said.contains(w));
    // "What makes you think so" speaks of no maker.
    let maker = ["that", "who", "whoever", "team", "agent", "people"].iter().any(|by| {
        ["builds", "built", "makes", "made", "works on"].iter().any(|does| said.contains(&format!(" {by} {does} you ")))
    });
    (maker || has(&[" your builders "]))
        && has(&[" change ", " make ", " add ", " build ", " fix ", " teach you ", " give you "])
}

/// "My test call went well.": a report of something good, with nothing asked and nothing to do.
pub(super) fn reports_good_news(utterance: &str, receivers: &[String]) -> bool {
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    let has = |any: &[&str]| any.iter().any(|w| said.contains(w));
    // Speech to text often leaves the question mark out.
    !utterance.trim_end().ends_with('?')
        && !has(&[" what ", " which ", " who ", " how ", " why ", " when ", " did ", " does ", " is it "])
        && said.split_whitespace().count() <= 16
        && has(&[" went well ", " went fine ", " worked well ", " works well ", " worked fine ", " works now ", " it worked ", " test worked ", " call worked ", " test passed ", " well done ", " good job ", " nice work ", " great work "])
        && !has(&[" not ", " but ", " no ", " and ", " except ", " now can ", " can you ", " please ", " tell ", " ask ", " should ", " want ", " need "])
        && hand_on(utterance, receivers) == HandOn::No
}

/// "That's great, nothing needs doing.": praise that asks for nothing.
pub(super) fn only_praises(utterance: &str) -> bool {
    let said = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    let has = |any: &[&str]| any.iter().any(|w| said.contains(w));
    !utterance.contains('?')
        && has(&[" good result ", " pretty cool ", " thats cool ", " thats great ", " thats good ", " thats awesome ", " great news ", " good news ", " nothing needs to be done ", " nothing new needs "])
        && !has(&[" what ", " which ", " who ", " how ", " why ", " when ", " can you ", " could you ", " please ", " tell ", " ask ", " make sure "])
        && !has(&[" but ", " however ", " except ", " need ", " want ", " still ", " wrong ", " broken "])
}

/// "Not me. You.": a short correction of what she just said; it belongs to that sentence.
pub(super) fn corrects_her(utterance: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
    let words: Vec<&str> = norm.split(' ').collect();
    words.len() <= 6 && matches!(words[0], "no" | "not") && words.iter().any(|w| matches!(*w, "you" | "me"))
}

/// His yes to "Was that for me?", with nothing else in it.
pub(super) fn says_yes(utterance: &str, cfg: &FrontConfig, receivers: &[String]) -> bool {
    let no = crate::voice::text::normalize_sentence(utterance).split(' ').any(|w| matches!(w, "no" | "nope" | "not" | "dont" | "wasnt"));
    says_it_was_for_her(utterance, &cfg.seat) || !no && has_consent_word(utterance) && points_back(utterance, receivers)
}

/// He asks her to do a thing: "..., please", "can you ..." (not to tell or say something), or a sentence that begins with
/// the verb ("tell" and "look" open what he says to others in the room, so they count only with the polite words).
pub(super) fn asks_her_to(utterance: &str) -> bool {
    let norm = crate::voice::text::normalize_sentence(utterance);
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
    utterance.contains('?') || begins_with(&crate::voice::text::normalize_sentence(utterance), STARTS)
}

pub(super) fn begins_with(norm: &str, starts: &[&str]) -> bool {
    starts.iter().any(|s| norm.strip_prefix(s).is_some_and(|rest| rest.starts_with(' ') && !rest.starts_with(" i ")))
}

/// Item (5): explicit consent word allowing `@ask` on a short reply like "yes, go ahead".
pub(super) fn has_consent_word(utterance: &str) -> bool {
    let padded = format!(" {} ", crate::voice::text::normalize_sentence(utterance));
    [" yes ", " yeah ", " yep ", " sure ", " please ", " go ahead "]
        .iter()
        .any(|w| padded.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::answers::points_elsewhere;
    use crate::voice::her_words::promises_later;

    // danger: reached-people: a correction of hers, a wish about the voice or a report of something good goes the wrong way
    #[test]
    fn a_correction_a_wish_for_the_voice_and_good_news_are_each_known() {
        assert!(corrects_her("Not me. You.") && !corrects_her("Not the lander, the gate.") && !corrects_her("No."));
        assert!(only_praises("That's great, nothing needs to be done.") && !only_praises("That's great, what landed?"));
        assert!(!only_praises("That's great, but the harbor page is empty."));
        for asked in ["Did you share that with the lead?", "Have you shared this with the team already?", "Did you have the team look at it?"] {
            assert!(classify_pass_policy(asked, &[]) != PassPolicy::OwnerPass, "{asked}");
        }
        assert!(classify_pass_policy("Could you have the team look at it?", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Please have somebody look at the lamp list.", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("It is empty. Can you get someone to look why that was?", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Have someone from the team tested it?", &[]) != PassPolicy::OwnerPass && classify_pass_policy("Do we have somebody on the lander?", &[]) != PassPolicy::OwnerPass);
        for his_life in ["I have someone at the door, one second.", "I have somebody coming over at six.", "I want someone at the door.", "I need someone here.", "I want someone here."] {
            assert!(classify_pass_policy(his_life, &[]) != PassPolicy::OwnerPass, "{his_life}");
        }
        assert!(classify_pass_policy("I think that is worth sharing. Have the team triage it.", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Good thing to share with whoever the lead is.", &[]) == PassPolicy::OwnerPass);
        assert!(classify_pass_policy("Did the team share that?", &[]) != PassPolicy::OwnerPass);
        assert!(wishes_for_the_voice("ask whoever it is that builds you to add a pause") && !wishes_for_the_voice("who built you?"));
        assert!(!wishes_for_the_voice("What makes you think I want to change that?"));
        assert!(!reports_good_news("so which one worked well", &[]));
        assert!(points_elsewhere("That is on the task row.") == Some(false) && points_elsewhere("The bank has answered and it is fixed, see the task for the rest.").is_none());
        assert!(reports_good_news("That worked well, nice work.", &[]) && !reports_good_news("It worked but the sound was quiet.", &[]));
    }

    #[test]
    fn cut_sentence_and_small_talk_guards_match_contract_turns() {
        assert!(is_cut_sentence("And just making sure any changes I'm requesting are being"));
        assert!(is_cut_sentence("And just making sure any changes I'm requesting are being."));
        assert!(is_cut_sentence("Can you check the"));
        assert!(!is_cut_sentence("Hey, can you hear me?"));
        assert!(!is_cut_sentence("What are you still waiting for?"));
        assert!(!is_cut_sentence("Ask the project-a lead and the project-b lead when their next release is."));
        assert!(!is_cut_sentence("Thanks, that's all."));

        assert!(is_pure_small_talk("Hey, can you hear me?"));
        assert!(is_pure_small_talk("Thanks, that's all."));
        assert!(is_pure_small_talk("Okay, thanks."));
        assert!(!is_pure_small_talk("Ask the lead when the next release comes out."));
        assert!(!is_pure_small_talk("The voice line is too quiet."));
        assert!(!is_pure_small_talk("How many things landed in the last hour?"));

        assert!(instead_of_about(
            "Actually, instead of release timing, check what is open.",
            "When is the orchard release?",
            "asked lead-seat: When is the orchard release?",
        ));
        assert!(!instead_of_about(
            "Why did it use HTTP instead of a socket?",
            "When is the orchard release?",
            "asked lead-seat: When is the orchard release?",
        ));
        assert!(!is_question_change_or_drop("Why did it use HTTP instead of a socket?"));
        // danger: reached-people: a side remark closes his open question, and the lead's answer is never told
        for (words, closes) in [
            ("Instead of asking the lead, check what is open.", true),
            ("Check what is open instead of asking him.", true),
            ("Instead of the orchard release, ask about the harbor one.", true),
            ("Actually, instead of that, look at the tests.", true),
            ("Tell the worker to fix it now instead of waiting for the review.", false),
            ("Why did it restart instead of checking the lock?", false),
            ("Use the small model instead of a big one for the release page.", false),
            ("Why a file instead of a table? And how is the release going?", false),
        ] {
            assert_eq!(instead_of_about(words, "When is the orchard release?", "asked lead-seat"), closes, "{words}");
        }
    }

    // danger: reached-people: a row stands in his name that he did not order, and an agent acts on it
    #[test]
    fn only_an_order_of_his_goes_out_as_his_word() {
        let names: Vec<String> = ["fleet-demokc-expert", "worker-one", "harbor-neon", "orchard-inc", "orchard", "meadow"].map(str::to_owned).to_vec();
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
        assert!(instead_of_about(
            "Actually, instead of release timing, check what is open.",
            "release timing",
            "asked lead-seat: when is the release?",
        ));
        assert!(is_question_change_or_drop("Actually, ask them about the harbor one."));
        assert!(!is_question_change_or_drop("Tell Monty to cancel that deploy."), "an order to somebody closed his open question");
        assert!(is_question_change_or_drop("Cancel that, and ask the lead about the harbor."));
        assert!(!is_question_change_or_drop("What is actually open on the lander?"), "the answer still out would never be told");
        assert!(!is_question_change_or_drop("Tell the worker to use JSON instead of YAML."), "unrelated instead of must not drop open questions");
        for words in ["Hold on.", "okay, hold on a second", "Hold on, let me cross the street."] {
            assert!(is_hold_phrase(words), "{words}");
        }
        for words in ["Hold on that release.", "Hold on, what did the lead say?"] {
            assert!(!is_hold_phrase(words), "{words}");
        }
    }

    // danger: reached-people: he is told he will be reminded and nobody reminds him
    #[test]
    fn what_he_wants_to_be_told_later_is_known_and_a_promise_of_hers_is_one() {
        for (words, reminded) in [
            ("Could you remind me to water the ferns tomorrow?", true),
            ("Remind me to ring the dentist at nine.", true),
            ("Keep an eye on the print queue for me tonight.", false),
            ("Let me know when the next build is out.", false),
            ("Okay, can you please tell me when the kiln is done?", false),
            ("Watch the oven timer for me.", false), ("Could you remind me? To water the ferns tomorrow.", true),
            ("Let me know if the glaze cracks.", false), ("Tell me as soon as the kiln cools.", false), ("Let me know once it has cooled.", false),
        ] {
            assert_eq!(wants_telling(words), Some(reminded), "{words}");
        }
        for words in [
            "Remind me what we said about the ferns.", "Tell me when it was.", "Tell me when the next build is.", "Can you tell me when the next train to the city leaves?", "Let me know.",
            "Don't remind me.", "Remind me to ring the dentist. Never mind.", "Watch this space.", "Tell me if the kiln is hot.", "Can you remind me? Is the kiln hot?",
        ] {
            assert_eq!(wants_telling(words), None, "{words}");
        }
        for words in ["Sure, I can remind you tomorrow.", "Got it, I\u{2019}ll remind you.", "I'll let you know.", "I'll keep an eye on it.", "I will tell you when it's done.", "I'll keep track of the list for tomorrow.", "I'll keep that in mind.", "I will keep it in mind."] {
            assert!(promises_later(words), "{words}");
        }
        assert!(!promises_later("I can not remind you.") && !promises_later("Shall the lead remind you?"));
    }
}
