//! The words of the model that he hears: cleaned, cut to length, and held back where they promise or claim too much.

use super::his_words::wants_it_all;
use super::text::normalize_sentence;

/// One answer read to him ends after so many sentences or words, whichever comes first; a sentence begun is spoken whole.
const MAX_SPOKEN_SENTENCES: usize = 3;
const MAX_SPOKEN_WORDS: usize = 60;
/// The question to him that ends a longer answer is still asked, when it is this short.
const MAX_CLOSING_QUESTION_WORDS: usize = 20;
/// Said where an answer that came back was cut; the call keeps the rest.
pub(crate) const MORE_LINE: &str = "There is more, say go on.";

/// True when a model output fragment looks like raw JSON rather than spoken prose.
pub(crate) fn looks_like_json(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('{') && (t.contains(':') || t.contains('"') || t.ends_with('}')) {
        return true;
    }
    if t.starts_with('[') && t.ends_with(']') && (t.contains("{\"") || t.contains("\":")) {
        return true;
    }
    ["\"action\":", "\"target_seat\":", "\"say\":", "\"confidence\":", "\"tool\":"]
        .iter()
        .any(|k| t.contains(k))
}

/// Words of the model to itself: about him as "the owner", or about what it has to do next. He never hears them. Only the
/// beginning of a sentence decides, so that "the owner of the repository" and "I need to know which one" are said.
/// `somebody_named`: an agent was named before in this answer, so "he" may be that one.
pub(crate) fn is_self_talk(sentence: &str, somebody_named: bool) -> bool {
    const LEAD_INS: &[&str] = &["so ", "okay ", "ok ", "hmm ", "well ", "now ", "and ", "but ", "since ", "because ", "here ", "it seems ", "it looks like ", "it sounds like ", "i think ", "i see "];
    const ADVERBS: &[&str] = &["just ", "also ", "now ", "still ", "probably ", "likely "];
    const DOES: &[&str] = &["is asking ", "is referring ", "is saying ", "seems to ", "wants me ", "wants to know "];
    const OWNER_DOES: &[&str] = &["wants ", "asks ", "asked ", "means ", "refers ", "would like ", "is looking for ", "seems ", "is requesting ", "is reporting ", "is telling ", "is talking "];
    const MUST: &[&str] = &["i need to ", "i should ", "i must ", "i have to ", "i will need to ", "ill need to "];
    const TASK: &[&str] = &[
        "clarify what ", "clarify which ", "clarify the request", "clarify the question", "clarify this request", "clarify before ",
        "respond briefly", "respond concisely", "respond directly", "respond in ", "respond to the owner", "respond to the user", "respond to the request", "respond to the question",
        "reply briefly", "reply concisely", "reply directly", "reply in ", "reply to the owner", "reply to the user", "reply to the request", "reply to the question",
        "answer briefly", "answer concisely", "answer directly", "answer in ", "answer the owner", "answer the user", "answer the request", "answer the question",
        "ask for clarification ", "keep it short ", "keep it brief ", "keep this short ", "keep my answer ", "be concise ", "be brief ", "not invent ",
    ];
    const ABOUT_HIM: &[&str] = &[" he means ", " he wants ", " he is asking ", " he refers ", " ask him ", " tell him ", " answer him "];
    const ABOUT_OWNER: &[&str] = &[" the owner means ", " the owner wants ", " the owner is ", " ask the owner ", " ask the user ", " the user means ", " the user wants ", " the user is asking "];
    const BARE_REFERS: &[&str] = &[" what that refers to ", " what this refers to ", " what it refers to "];
    const THINKS: &[&str] = &["", "about what ", "step by step ", "this through "];
    const INSTRUCTED: &[&str] = &["my instructions ", "the instructions say ", "according to my instructions ", "according to the instructions "];
    const UNCLEAR: &[&str] = &["the request is unclear ", "the request is ambiguous ", "the question is unclear ", "the question is ambiguous "];

    let expanded = sentence.to_lowercase().replace('\u{2019}', "'").replace("he's ", "he is ").replace("it's ", "it is ").replace("owner's asking", "owner is asking");
    let words = format!("{} ", crate::voice::text::normalize_sentence(&expanded));
    let mut said = words.as_str();
    while let Some(rest) = LEAD_INS.iter().find_map(|l| said.strip_prefix(l)) {
        said = rest;
    }
    let whole = format!(" {said}");
    // Any sentence addressing him as "you"/"your" is spoken to him, never self-talk.
    if [" you ", " your ", " youre ", " youve ", " youll "].iter().any(|w| whole.contains(w)) {
        return false;
    }
    let starts = |rest: &str, list: &[&str]| list.iter().any(|p| rest.starts_with(p));
    let does = |rest: &str| ADVERBS.iter().find_map(|a| rest.strip_prefix(a)).unwrap_or(rest).to_owned();
    if let Some(rest) = said.strip_prefix("the owner ").map(does) {
        return starts(&rest, DOES) || starts(&rest, OWNER_DOES);
    }
    if let Some(rest) = said.strip_prefix("the user ").map(does) {
        return starts(&rest, DOES);
    }
    if let Some(rest) = said.strip_prefix("he ").map(does) {
        return !somebody_named && (starts(&rest, DOES) || rest.starts_with("means "));
    }
    if let Some(rest) = said.strip_prefix("let me think ") {
        return THINKS.iter().any(|t| if t.is_empty() { rest.is_empty() } else { rest.starts_with(t) });
    }
    // Something to be settled with somebody else: speech.
    if whole.contains(" with the ") {
        return false;
    }
    let of_him = ABOUT_OWNER.iter().any(|p| whole.contains(p))
        || BARE_REFERS.iter().any(|p| whole.ends_with(p))
        || (!somebody_named && ABOUT_HIM.iter().any(|p| whole.contains(p)));
    if let Some(rest) = MUST.iter().find_map(|m| said.strip_prefix(m)) {
        return of_him || starts(rest, TASK);
    }
    let unsure = said.starts_with("im not sure ")
        || said.starts_with("i am not sure ")
        || said.starts_with("i dont know ")
        || said.starts_with("i do not know ")
        || said.starts_with("it is unclear ")
        || said.starts_with("it is not clear ");
    (unsure && of_him) || starts(said, INSTRUCTED) || starts(said, UNCLEAR)
}

/// A sentence of hers that is real speech, turned into the words she says to his face: "the owner" becomes "you"
/// (voice_talk_rules.txt line 1), and the one verb right behind it takes the form of "you". Words that name a thing
/// of his rather than him are left as they are: "the owner of ...", "the owner field", "the owner column",
/// "the owner setting", "the owner's page of ..." and "an owner".
pub(crate) fn to_him(sentence: &str) -> String {
    const KEEP_AFTER: &[&str] = &["of", "field", "column", "setting"];
    const VERBS: &[(&str, &str)] = &[
        ("is", "are"), ("was", "were"), ("has", "have"), ("wants", "want"), ("needs", "need"),
        ("asks", "ask"), ("means", "mean"), ("says", "say"), ("seems", "seem"),
        ("isn't", "aren't"), ("hasn't", "haven't"), ("doesn't", "don't"),
    ];
    let word_of = |t: &str| t.trim_matches(|c: char| !c.is_alphabetic()).to_ascii_lowercase();
    let lead_of = |t: &str| t.chars().take_while(|c| !c.is_alphabetic()).collect::<String>();
    let trail_of = |t: &str| t.chars().rev().take_while(|c| !c.is_alphabetic()).collect::<String>();
    let toks: Vec<&str> = sentence.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let word = toks[i];
        let lower = word.to_ascii_lowercase();
        let (plain, possessive) = match lower.strip_suffix("'s").or_else(|| lower.strip_suffix("\u{2019}s")) {
            Some(bare) => (bare.trim_matches(|c: char| !c.is_alphabetic()).to_owned(), true),
            None => (word_of(word), false),
        };
        let after_the = i > 0 && out.last().is_some_and(|w| word_of(w) == "the");
        if after_the && plain == "owner" {
            let next = toks.get(i + 1).map(|t| word_of(t));
            let keep = next.as_deref().is_some_and(|n| KEEP_AFTER.contains(&n))
                || (possessive && next.as_deref() == Some("page") && toks.get(i + 2).is_some_and(|t| word_of(t) == "of"));
            if !keep {
                out.pop();
                let starts_sentence = out.iter().all(|w| !w.chars().any(|c| c.is_alphanumeric()));
                let form = if possessive { "your" } else { "you" };
                let form = if starts_sentence {
                    let mut c = form.chars();
                    format!("{}{}", c.next().unwrap_or('y').to_ascii_uppercase(), c.as_str())
                } else {
                    form.to_owned()
                };
                out.push(format!("{}{form}{}", lead_of(word), trail_of(word)));
                i += 1;
                if let Some(v) = toks.get(i) {
                    if let Some((_, second)) = VERBS.iter().find(|(w, _)| word_of(v) == *w) {
                        out.push(format!("{second}{}", trail_of(v)));
                        i += 1;
                    }
                }
                continue;
            }
        }
        out.push(word.to_owned());
        i += 1;
    }
    out.join(" ")
}

/// A question back to him about what he means: then nobody else is asked for the same words.
pub(crate) fn asks_what_he_means(sentence: &str) -> bool {
    const BACK: &[&str] = &[
        " could you clarify ", " can you clarify ", " please clarify ", " what do you mean ", " what are you referring ", " not sure what you mean ",
        " dont know what you mean ", " which one do you mean ", " could you tell me which ", " can you tell me which ",
        " what should i ", " what exactly should i ",
    ];
    const WHICH_YOU: &[&str] = &[
        " you mean ", " you want ", " you are referring ", " youre referring ",
        " you meant ", " you asked ", " you are asking ", " youre asking ", " you are talking ", " youre talking ",
    ];
    let norm = format!(" {} ", crate::voice::text::normalize_sentence(sentence));
    if BACK.iter().any(|b| norm.contains(b)) {
        return true;
    }
    (norm.contains(" not sure which ") || norm.contains(" dont know which "))
        && WHICH_YOU.iter().any(|w| norm.contains(w))
}

/// An offer to do what he has already asked for ("I can ask if you want me to"), or a denial of it: its row goes out.
pub(crate) fn offers_to_ask(sentence: &str) -> bool {
    let norm = format!(" {} ", crate::voice::text::normalize_sentence(sentence));
    [" want me to ", " would you like me to ", " like me to ", " shall i ", " i can pass ", " i cant ask ", " i cannot ask ", " outside what i cover "].iter().any(|o| norm.contains(o))
}

/// Clean spoken text for TTS (Contract §1): strip markdown, bullet/numbered list prefixes,
/// code fences, JSON payloads, and IDs of 8 or more hex digits, without clipping long sentences.
pub(crate) fn clean_spoken_talk(raw: &str) -> String {
    if looks_like_json(raw) {
        return String::new();
    }
    let mut text = raw.replace("```", " ");
    text = text.replace('`', "");
    text = text.replace("**", "");
    text = text.replace("__", "");
    // Strip leading markdown headings or list bullets (`# `, `- `, `* `, `1. `).
    let mut lines_out = Vec::new();
    for line in text.lines() {
        let mut t = line.trim();
        t = t.trim_start_matches('#').trim();
        if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| t.strip_prefix("• ")) {
            t = rest.trim();
        } else {
            let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() && digits.len() <= 3 {
                if let Some(rest) = t[digits.len()..].strip_prefix(". ").or_else(|| t[digits.len()..].strip_prefix(") ")) {
                    t = rest.trim();
                }
            }
        }
        if !t.is_empty() {
            lines_out.push(t.to_owned());
        }
    }
    let joined = lines_out.join(" ");
    // Strip standalone hex IDs of 8 or more hex digits (e.g. commit SHAs, row IDs) while keeping ordinary words.
    let mut words_out = Vec::new();
    for tok in joined.split_whitespace() {
        let core = tok.trim_matches(|c: char| !c.is_alphanumeric());
        if is_long_hex_id(core) {
            continue;
        }
        // Also strip italic single `*word*` and trailing `-gen<N>` internal version suffixes.
        let mut clean_tok = tok.replace('*', "");
        if let Some((stem, tail)) = clean_tok.rsplit_once("-gen") {
            if !stem.is_empty() && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                clean_tok = stem.to_owned();
            }
        }
        if !clean_tok.is_empty() {
            words_out.push(clean_tok);
        }
    }
    words_out.join(" ").trim().to_owned()
}

fn is_long_hex_id(core: &str) -> bool {
    if core.len() < 8 {
        return false;
    }
    if !core.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    // Must contain at least one digit (avoid stripping real English words made of a-f like "feedback" / "defaced").
    let has_digit = core.bytes().any(|b| b.is_ascii_digit());
    let has_hex_letter = core.bytes().any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
    has_digit && (has_hex_letter || core.len() >= 10)
}

/// How much of one answer is read to him. The model is asked for three sentences and does not hold it, so every
/// answer passes here: what he is told at once, what comes back from a look-up, what an agent replied.
pub(crate) struct SpokenCap {
    all: bool,
    /// A tone's own limit, which no sentence after the first goes over.
    most: Option<usize>,
    sentences: usize,
    words: usize,
    withheld: Vec<String>,
}

impl SpokenCap {
    /// The cap for the answer to `asked`; `most` is the limit of the tone, if it has one.
    pub(crate) fn new(asked: &str, most: Option<usize>) -> Self {
        Self { all: wants_it_all(asked), most, sentences: 0, words: 0, withheld: Vec::new() }
    }

    /// Whether the next sentence of the answer is spoken; one that is not, or that would go over the limit, is withheld.
    pub(crate) fn admits(&mut self, sentence: &str) -> bool {
        let count = sentence.split_whitespace().count();
        if !self.all && (!self.withheld.is_empty() || self.sentences >= MAX_SPOKEN_SENTENCES || !self.fits(count, self.most.unwrap_or(MAX_SPOKEN_WORDS))) {
            self.withheld.push(sentence.to_owned());
            return false;
        }
        self.sentences += 1;
        self.words += count;
        true
    }

    fn fits(&self, count: usize, most: usize) -> bool {
        self.sentences == 0 || self.words + count <= most
    }

    /// The answer is over: the short question to him it ended with, which is spoken after all, and the rest that is not.
    pub(crate) fn close(mut self) -> (Option<String>, String) {
        let short = |count: usize| count <= MAX_CLOSING_QUESTION_WORDS && self.most.is_none_or(|most| self.fits(count, most));
        let asks = self.withheld.last().is_some_and(|s| s.ends_with('?') && short(s.split_whitespace().count()));
        let question = if asks { self.withheld.pop() } else { None };
        (question, self.withheld.join(" "))
    }

    /// A whole answer that came back: what is read to him, and the rest.
    pub(crate) fn cut(asked: &str, text: &str, most: Option<usize>) -> (String, String) {
        let mut cap = Self::new(asked, most);
        let mut said: Vec<String> = crate::voice::text::split_sentences_for_dedup(text).into_iter().filter(|s| cap.admits(s)).collect();
        if cap.withheld.is_empty() {
            return (text.to_owned(), String::new());
        }
        let (question, rest) = cap.close();
        if !rest.is_empty() {
            said.push(MORE_LINE.to_owned());
        }
        said.extend(question);
        (said.join(" "), rest)
    }
}

/// A lead's answer to a report he asked for, up to this long, is read whole.
const MOST_REPORT_SENTENCES: usize = 5;
const MOST_REPORT_WORDS: usize = 110;

/// `(read, rest)` of such an answer. What is held back of a longer one are its figures, never the things he asked for.
pub(crate) fn cut_report(text: &str) -> (String, String) {
    let all = crate::voice::text::split_sentences_for_dedup(text);
    let words = |s: &str| s.split_whitespace().count();
    let figures = |s: &str| {
        let n = s.split_whitespace().filter(|w| w.chars().any(|c| c.is_ascii_digit())).count();
        n >= 2 && n * 6 >= words(s)
    };
    let mut kept = vec![true; all.len()];
    let over = |kept: &[bool]| {
        let (n, total) = all.iter().zip(kept).filter(|(_, k)| **k).fold((0, 0), |(n, total), (s, _)| (n + 1, total + words(s)));
        n > 1 && (n > MOST_REPORT_SENTENCES || total > MOST_REPORT_WORDS)
    };
    // The figures go first, from the last; only then whatever stands last.
    for only_figures in [true, false] {
        for at in (0..all.len()).rev() {
            if over(&kept) && (!only_figures || figures(&all[at])) {
                kept[at] = false;
            }
        }
    }
    let pick = |want: bool| all.iter().zip(&kept).filter(|(_, k)| **k == want).map(|(s, _)| s.as_str()).collect::<Vec<_>>().join(" ");
    let (mut read, rest) = (pick(true), pick(false));
    if !rest.is_empty() {
        read = format!("{read} {MORE_LINE}");
    }
    (read, rest)
}

/// Of the sentences [`claims_agent_asked`] finds: one that says what was done before, not what is done now.
pub(crate) fn claims_asked_before(sentence: &str) -> bool {
    handed_on_by_her(sentence) == Some(true)
}

/// True when a spoken sentence claims we asked/passed to an agent (Contract §0e #2: hold back
/// until the room row actually exists!).
pub(crate) fn claims_agent_asked(sentence: &str) -> bool {
    let mut lower = sentence.to_ascii_lowercase().replace('\u{2019}', "'");
    for his in ["you were asking ", "you're asking ", "you are asking ", "you asking ", "from you was asking ", "i heard was asking "] {
        lower = lower.replace(his, "");
    }
    // Those with no "I" in them.
    const PATTERNS: &[&str] = &["telling the ", "passing it ", "passing this ", "asking ", "sent that to ", "sent to ", "sending that to ", "passing that to ", "passed that to "];
    PATTERNS.iter().any(|p| lower.contains(p)) || handed_on_by_her(&lower).is_some()
}

/// "I'll flag it", "I have reported that", "let me raise it", "Flagged it.": she says that something is or was handed on.
/// Some(true): each time as done before. "I'll tell you" hands on nothing, nor does "I have not flagged it" or "Shall I?".
fn handed_on_by_her(sentence: &str) -> Option<bool> {
    // The verb, its past and its "-ing".
    const VERBS: &[[&str; 3]] = &[
        ["ask", "asked", "asking"], ["tell", "told", "telling"], ["pass", "passed", "passing"], ["forward", "forwarded", "forwarding"],
        ["send", "sent", "sending"], ["let", "let", "letting"], ["flag", "flagged", "flagging"], ["report", "reported", "reporting"],
        ["raise", "raised", "raising"], ["escalate", "escalated", "escalating"], ["log", "logged", "logging"], ["file", "filed", "filing"],
        ["make", "made", "making"],
    ];
    const HELPERS: &[&str] = &["will", "ll", "have", "ve", "had", "am", "m", "just", "already", "also", "now", "then", "going", "to", "gonna", "definitely", "certainly", "actually", "been", "went", "ahead", "and"];
    const NOT_DONE: &[&str] = &["shall", "should", "can", "could", "may", "might", "do", "did", "would", "if"];
    let mut found = None;
    for clause in sentence.to_ascii_lowercase().split(['.', '!', '?', ';', ':', ',']) {
        let words: Vec<&str> = clause.split(|c: char| !c.is_ascii_alphabetic()).filter(|w| !w.is_empty()).collect();
        for at in 0..words.len() {
            let (from, by_let) = match () {
                () if words[at] == "i" && !(at > 0 && NOT_DONE.contains(&words[at - 1])) => (at + 1, false),
                () if words[at..].starts_with(&["let", "me"]) => (at + 2, true),
                // "Flagged it.", "Flagging that now."
                () if at == 0 && words.get(1).is_some_and(|w| ["it", "this", "that"].contains(w)) && VERBS.iter().any(|v| v[1..].contains(&words[0])) => (0, false),
                () => continue,
            };
            let helpers = words[from..].iter().take_while(|w| HELPERS.contains(w)).count();
            let Some(verb) = words.get(from + helpers) else { continue };
            let Some((forms, form)) = VERBS.iter().find_map(|forms| Some((forms, forms.iter().position(|f| f == verb)?))) else { continue };
            let after = &words[from + helpers + 1..];
            let next = after.first().copied().unwrap_or("");
            // "I'll tell you", "I'll let you know", "I'll report back", "I reported nothing".
            if ["you", "nothing", "no", "back"].contains(&next) || next == "me" && forms[0] == "let" || forms[0] == "make" && !after.starts_with(&["a", "note"]) {
                continue;
            }
            let will = by_let || words[from..from + helpers].iter().any(|w| ["will", "ll", "am", "m", "going", "gonna"].contains(w));
            let before = form == 1 && !will;
            found = Some(found.unwrap_or(true) && before);
        }
    }
    found
}

/// A sentence of hers that promises to come back to him later. She can not: it stands only when an agent has a row that will.
pub(crate) fn promises_later(sentence: &str) -> bool {
    let lower = sentence.to_ascii_lowercase().replace('\u{2019}', "'");
    const PROMISES: &[&str] = &["remind you", "let you know", "keep an eye", "tell you when", "keep you posted", "keep track", "keep that in mind", "keep it in mind"];
    ["i'll ", "i will ", "i can "].iter().any(|i| lower.match_indices(i).any(|(at, _)| PROMISES.iter().any(|p| lower[at + i.len()..].starts_with(p))))
}

/// Fault B: detect a spoken promise to check/look up/find out so we never leave a dangling promise
/// when the model forgot to emit `@look` or `@ask`.
pub(super) fn promises_lookup_or_check(spoken: &str) -> bool {
    before_the_promise(spoken).is_some()
}

/// "I cannot tell that from here.": she has not looked yet.
pub(super) fn knows_nothing_of_it(sentence: &str) -> bool {
    let norm = normalize_sentence(sentence);
    ["i cannot tell", "i cant tell", "i have no ", "i dont have any record", "i dont have any information", "i dont know"].iter().any(|start| norm.starts_with(start))
}

/// "Okay, let me check that.": she looks, and nothing else is in it that he would miss unsaid.
pub(super) fn only_says_she_looks(sentence: &str) -> bool {
    let Some(first) = before_the_promise(sentence) else { return normalize_sentence(sentence) == "one moment" };
    matches!(normalize_sentence(&first).as_str(), "" | "okay" | "ok" | "sure" | "yes" | "one moment") && sentence.split_whitespace().count() <= 12
}

/// What stands before the first promise to look something up; None: there is no such promise.
fn before_the_promise(spoken: &str) -> Option<String> {
    let mut lower = spoken.to_lowercase().replace('\u{2019}', "'");
    const CUES: &[&str] = &[
        "let me check",
        "let me look",
        "let me find out",
        "i'll check",
        "i will check",
        "i'm checking",
        "i am checking",
        "i'll look",
        "i will look",
        "i'll find out",
        "i will find out",
        "checking on ",
        "checking what ",
        "looking up ",
        "let me try ",
    ];
    lower.truncate(CUES.iter().filter_map(|c| lower.find(c)).min()?);
    Some(lower)
}

/// Fault F: drop false `"Let me try again"` sentences when no retry look-up is actually running.
pub(super) fn strip_false_retry_promises(sentences: &[String]) -> String {
    let kept: Vec<&str> = sentences
        .iter()
        .map(String::as_str)
        .filter(|s| {
            let l = s.to_ascii_lowercase();
            !(l.contains("try again") || l.contains("trying again"))
        })
        .collect();
    kept.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::his_words::{looks_like_action_request, may_be_to_others};
    use crate::voice::parser::{Directive, StreamEvent, TalkStreamParser};
    use crate::voice::room_watch::clean_reply_text;

    // danger: lost-data: lead replies prefixed with [ACT]/[FYI] are dropped, or action orders and lookup promises vanish
    #[test]
    fn phase2_reply_tags_lookup_promises_and_action_requests() {
        assert_eq!(
            clean_reply_text("[ACT] [FYI] Release ships Friday if checks pass.").as_deref(),
            Some("Release ships Friday if checks pass.")
        );
        assert_eq!(clean_reply_text("[hook] auto-notice"), None);
        assert_eq!(clean_reply_text(r#"{"kind":"raw"}"#), None);
        assert!(promises_lookup_or_check("Let me check what project-a is working on."));
        assert!(!promises_lookup_or_check("Zero things landed in the last hour."));
        assert_eq!(
            strip_false_retry_promises(&[
                "I could not read the tasks just now.".into(),
                "Let me try again for you.".into(),
            ]),
            "I could not read the tasks just now."
        );
        assert!(looks_like_action_request("And just making sure any changes I'm requesting are being tested before they land.", &[]));
        for ours in ["I want the settings page to load faster.", "We should add a test for the lander.", "I want to change that.", "I want the pictures to load faster."] {
            assert!(looks_like_action_request(ours, &[]), "{ours}");
        }
        for (said, others) in [("Two coffees, please.", true), ("The soup is cold.", true), ("Open the garage door.", true), ("The page is too slow.", false), ("Pause the trains, please.", false), ("I want the header blue, please.", false), ("Meadow needs a rest.", false), ("Is it going to snow tonight?", false)] {
            assert_eq!(may_be_to_others(said, &["meadow".to_owned()]), others, "{said}");
        }
        assert!(looks_like_action_request("We should give meadow a rest.", &["meadow".to_owned()]));
        assert!(!looks_like_action_request("We should paint the kitchen in a lighter color next year.", &[]));
        assert!(!looks_like_action_request("I want to talk about the plan for next week.", &["harbor-claude-next".to_owned()]), "a word of the calendar names a seat");
        assert!(!looks_like_action_request("I want to know what landed.", &[]));
        assert!(!looks_like_action_request("Hey, can you hear me?", &[]));
        assert!(!looks_like_action_request("Do I need an umbrella today?", &[]));
    }

    // danger: false-green: he hears "I'll let the lead know" and nothing goes out
    #[test]
    fn a_promise_to_tell_somebody_is_held_until_it_is_kept() {
        for words in [
            "I'll let the fleet lead know.", "I\u{2019}ll tell them now.", "Telling the lead now.", "I'll pass that on.", "I'll flag it.", "Let me report that.", "I am raising it now.",
            "I've escalated it to the lead.", "I logged that.", "I'm going to file it.", "I will make a note of it.", "I have made a note of that.", "Flagged it.", "Flagging that now.", "I've been flagging it.", "I went ahead and reported it.",
        ] {
            assert!(claims_agent_asked(words), "{words}");
        }
        for words in [
            "I'll tell you when it's back.", "I'll let you know.", "All tests are passing now.", "You were asking what to pack for the mountains.", "What were you asking about?",
            "The report says it rained.", "There is a flag on the page.", "I reported nothing.", "I have not flagged it.", "You flagged it yesterday.", "Shall I flag it?", "I would report it.",
            "I'll report back when it is done.", "I can file that if you like.",
        ] {
            assert!(!claims_agent_asked(words), "{words}");
        }
        for (words, before) in [("I flagged it.", true), ("I have reported that.", true), ("I'll flag it.", false), ("I asked the lead and I'll flag it.", false)] {
            assert_eq!(claims_asked_before(words), before, "{words}");
        }
    }

    // danger: reached-people: his own assistant talks about him, or an agent is woken in his name for nothing
    #[test]
    fn words_of_the_model_to_itself_are_not_spoken_and_speech_like_them_is() {
        for (to_itself, speech) in [
            ("The owner is asking for more detail, but I need to clarify what \"that\" refers to.", "The owner of the repository is asking for more detail."),
            ("The owner wants the long version of what?", "You want the long version of what?"),
            ("The owner asked about the release.", "You asked about the release."),
            ("It seems the owner is referring to the release.", "It seems the release is on Friday."),
            ("The owner's asking for a recap.", "The owner's page is up again."),
            ("The owner is talking to somebody else.", "The owner field is empty in that file."),
            ("The user is asking about the release.", "The user table is back."),
            ("Okay, the user wants to know what landed.", "The user wants a refund, says the ticket."),
            ("He is asking for the long version.", "The fleet lead is asking for the long version."),
            ("He's referring to the last answer.", "He's done with the last check."),
            ("I need to clarify what he means.", "I need to know which one."),
            ("I need to clarify the request.", "I need to clarify that with the lead."),
            ("I should ask for clarification.", "I should have it in a minute."),
            ("I should respond briefly.", "I should say that the count is an hour old."),
            ("I must keep it short.", "I must have missed that."),
            ("I'm not sure what the owner means.", "I'm not sure what you mean."),
            ("Let me think.", "Let me look."),
            ("Let me think about what that refers to.", "Let me think about the lander."),
            ("My instructions say to be brief.", "The lead's instructions say Friday."),
            ("The question is ambiguous.", "The question is still out with the lead."),
        ] {
            assert!(is_self_talk(to_itself, false), "he hears: {to_itself}");
            assert!(!is_self_talk(speech, false), "he does not hear: {speech}");
        }
        assert!(!is_self_talk("He is asking for another hour.", true), "the lead, named before, is \"he\"");

        let mut parser = TalkStreamParser::new();
        let mut said = Vec::new();
        parser.push("The owner is asking for more detail, but I need to clarify what \"that\" refers to.\n@ask lead what is the status?\n", &mut said);
        parser.finish(&mut said);
        assert!(parser.unsure() && !said.iter().any(|e| matches!(e, StreamEvent::Sentence(_))), "{said:?}");
        assert!(asks_what_he_means("I'm not sure which second one you mean.") && !asks_what_he_means("The lead asks which build it was."));
    }

    // danger: reached-people: she talks about him to his face
    #[test]
    fn no_spoken_row_calls_him_the_owner_after_self_talk_has_passed() {
        for (said, spoken) in [
            ("Then the owner wants it on Friday.", "Then you want it on Friday."),
            ("It waits for the owner's answer.", "It waits for your answer."),
            ("I told the owner that.", "I told you that."),
            ("The owner of the repository merged it.", "The owner of the repository merged it."),
            ("The owner field is empty in that file.", "The owner field is empty in that file."),
            ("So the owner is done.", "So you are done."),
            ("It waits for the owner.", "It waits for you."),
            ("Shall I ask the owner?", "Shall I ask you?"),
            ("The owner has landed it.", "You have landed it."),
            ("The owner isn't sure.", "You aren't sure."),
            ("The owner doesn't want it.", "You don't want it."),
        ] {
            assert_eq!(to_him(said), spoken, "{said}");
        }
        let mut parser = TalkStreamParser::new();
        let mut said = Vec::new();
        parser.push("I checked. I told the owner that.\n", &mut said);
        parser.finish(&mut said);
        let rows: Vec<String> = said.iter().filter_map(|e| match e { StreamEvent::Sentence(s) => Some(s.clone()), _ => None }).collect();
        assert!(!rows.iter().any(|r| r.to_ascii_lowercase().contains("the owner")), "{rows:?}");
        assert!(rows.iter().any(|r| r == "I told you that."), "{rows:?}");
    }

    // danger: lost-data: real spoken answers or @ask directives are swallowed by over-broad self-talk or uncertainty guards
    #[test]
    fn spoken_answers_and_lead_asks_are_not_swallowed_as_self_talk_or_unsure() {
        for speech in [
            "He's asking you to approve the release.",
            "The user is asking you for a refund.",
            "The owner is asking your team to check.",
            "The user is requesting a refund on ticket 42.",
            "I should answer that: three PRs landed today.",
            "I need to clarify that: the count only includes active lanes.",
            "It's not clear what that refers to in the deploy log.",
            "Let me think about that for a second.",
        ] {
            assert!(!is_self_talk(speech, false), "real speech swallowed: {speech}");
        }

        // Sentence-initial "Lead" sets somebody_named so a follow-up "He is ..." is kept.
        for pair in [
            "Lead is still checking. He is talking about the landing door.",
            "Lead is still checking. He is asking for another hour.",
        ] {
            let mut p = TalkStreamParser::new();
            let mut evs = Vec::new();
            p.push(pair, &mut evs);
            p.finish(&mut evs);
            let sents: Vec<_> = evs.iter().filter_map(|e| match e { StreamEvent::Sentence(s) => Some(s.as_str()), _ => None }).collect();
            assert_eq!(sents.len(), 2, "pair={pair} sents={sents:?}");
        }

        // Bug 2: uncertainty about code/commits does not count as asking what the owner means.
        assert!(!asks_what_he_means("I don't know which commit broke CI."));
        assert!(!asks_what_he_means("I'm not sure which PR caused the failure."));
        assert!(asks_what_he_means("I'm not sure which one you mean."));
        assert!(asks_what_he_means("I don't know which branch you want."));

        // Bug 3: confident self-talk mentioning "referring" or "means" must not set parser.unsure().
        for confident in [
            "The owner is referring to the deploy ticket.\n@ask lead what is the status?\n",
            "The owner means the Friday release.\n@ask lead is Friday still on track?\n",
        ] {
            let mut p = TalkStreamParser::new();
            let mut evs = Vec::new();
            p.push(confident, &mut evs);
            p.finish(&mut evs);
            assert!(p.saw_self_talk() && !p.unsure(), "confident self-talk marked unsure: {confident}");
            assert!(evs.iter().any(|e| matches!(e, StreamEvent::Directive(Directive::Ask(_)))), "{evs:?}");
        }
        let mut p = TalkStreamParser::new();
        let mut evs = Vec::new();
        p.push("I'm not sure what the owner means.\n@ask lead status?\n", &mut evs);
        p.finish(&mut evs);
        assert!(p.unsure());
    }
}
