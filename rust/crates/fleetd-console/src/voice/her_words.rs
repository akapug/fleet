//! The words of the model that he hears: cut into sentences as they stream in, cleaned, and known where they promise or claim
//! something.

use super::text::normalize_sentence;

/// Clean spoken text for TTS (Contract §1): strip markdown, bullet/numbered list prefixes,
/// code fences, JSON payloads, and IDs of 8 or more hex digits, without clipping long sentences.
pub(crate) fn clean_spoken_talk(raw: &str) -> String {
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

/// "I'll flag it", "I have reported that", "let me raise it", "Flagged it.": she says that something is or was handed on.
/// Some(true): each time as done before. "I'll tell you" hands on nothing, nor does "I have not flagged it" or "Shall I?".
pub(super) fn handed_on_by_her(sentence: &str) -> Option<bool> {
    // The verb, its past and its "-ing".
    const VERBS: &[[&str; 3]] = &[
        ["ask", "asked", "asking"], ["tell", "told", "telling"], ["pass", "passed", "passing"], ["forward", "forwarded", "forwarding"],
        ["send", "sent", "sending"], ["let", "let", "letting"], ["flag", "flagged", "flagging"], ["report", "reported", "reporting"],
        ["raise", "raised", "raising"], ["escalate", "escalated", "escalating"], ["log", "logged", "logging"], ["file", "filed", "filing"],
        ["make", "made", "making"],
    ];
    const HELPERS: &[&str] = &["will", "ll", "have", "ve", "had", "am", "m", "just", "already", "also", "now", "then", "going", "to", "gonna", "definitely", "certainly", "actually", "been", "did", "went", "ahead", "and"];
    const OUT: &[&str] = &["sent", "passed", "forwarded"];
    const NOT_DONE: &[&str] = &["shall", "should", "can", "could", "may", "might", "do", "did", "would", "if"];
    let mut found = None;
    for clause in sentence.to_ascii_lowercase().split(['.', '!', '?', ';', ':', ',']) {
        let words: Vec<&str> = clause.split(|c: char| !c.is_ascii_alphabetic()).filter(|w| !w.is_empty()).collect();
        for at in 0..words.len() {
            let (from, by_let) = match () {
                () if words[at] == "i" && !(at > 0 && NOT_DONE.contains(&words[at - 1])) => (at + 1, false),
                () if words[at..].starts_with(&["let", "me"]) => (at + 2, true),
                // "Flagged it.", "Flagging that now."
                () if at == 0 && (words.get(1).is_some_and(|w| ["it", "this", "that"].contains(w)) || OUT.contains(&words[0]) && words.get(1).is_none_or(|w| ["to", "on"].contains(w))) && VERBS.iter().any(|v| v[1..].contains(&words[0])) => (0, false),
                // "It is sent to the lead.", "It has been passed on."
                () if at == 0 && ["it", "that"].contains(&words[0]) && words[1..].iter().any(|w| OUT.contains(w)) && (["is", "s"].contains(&words[1]) || words[1..].starts_with(&["has", "been"])) => (2, false),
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
            let before = (form == 1 || words[from..from + helpers].contains(&"did")) && !will;
            found = Some(found.unwrap_or(true) && before);
        }
    }
    found
}

/// An offer to do what he has already asked for ("I can ask if you want me to"), or a denial of it: its row goes out.
pub(crate) fn offers_to_ask(sentence: &str) -> bool {
    let norm = format!(" {} ", normalize_sentence(sentence));
    [" want me to ", " would you like me to ", " like me to ", " shall i ", " i can pass ", " i cant ask ", " i cannot ask ", " outside what i cover "].iter().any(|o| norm.contains(o))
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

/// The model's words as they stream in, given out as whole sentences. What it writes as a call, as JSON or as its own thinking is
/// not speech: from there on nothing of that answer is spoken.
#[derive(Default)]
pub(super) struct Sentences {
    buf: String,
    /// Something came that is no speech.
    pub(super) broken: bool,
}

impl Sentences {
    pub(super) fn push(&mut self, piece: &str, out: &mut Vec<String>) {
        for c in piece.chars().filter(|_| !self.broken).collect::<Vec<_>>() {
            if c.is_whitespace() && self.ends_a_sentence() {
                self.give(out);
            } else if c == '\n' {
                self.buf.push(' ');
            } else {
                self.buf.push(c);
            }
            // The mark may still be growing: only what stands before it is a sentence.
            if let Some(at) = no_speech(&self.buf) {
                self.buf.truncate(at);
                self.give(out);
                self.broken = true;
                return;
            }
        }
    }

    pub(super) fn finish(&mut self, out: &mut Vec<String>) {
        // "<func" at the end is the beginning of a mark that never came whole.
        if let Some(at) = self.buf.rfind('<').filter(|at| !self.buf[*at..].contains(char::is_whitespace)) {
            self.buf.truncate(at);
        }
        self.give(out);
    }

    fn give(&mut self, out: &mut Vec<String>) {
        let said = clean_spoken_talk(&std::mem::take(&mut self.buf));
        if said.chars().any(char::is_alphanumeric) {
            out.push(said);
        }
    }

    fn ends_a_sentence(&self) -> bool {
        let said = self.buf.trim_end_matches(['"', '\'', ')', ']']);
        let Some(last) = said.chars().last().filter(|c| matches!(c, '.' | '?' | '!')) else { return false };
        let word = said.trim_end_matches('.').rsplit(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_lowercase();
        // "Mr." ends none, nor does "1." before a point of a list.
        said.chars().filter(|c| c.is_alphanumeric()).count() >= 2
            && !(last == '.' && (matches!(word.as_str(), "mr" | "mrs" | "ms" | "dr" | "st" | "vs" | "eg" | "ie") || !said.contains(char::is_alphabetic)))
    }
}

/// Where in `said` begins what nobody should hear.
fn no_speech(said: &str) -> Option<usize> {
    let marks = ["<function", "<tool_call", "<parameter", "<think", "</", "```", "{\""].iter().filter_map(|mark| said.find(mark));
    marks.chain(said.trim_start().starts_with('{').then(|| said.len() - said.trim_start().len())).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: reached-people: a call, a payload or a thought of the model is read aloud to him
    #[test]
    fn words_come_out_as_whole_sentences_and_nothing_else_of_an_answer_does() {
        let told = |text: &str, by: usize| {
            let (mut words, mut out) = (Sentences::default(), Vec::new());
            text.chars().collect::<Vec<_>>().chunks(by).for_each(|part| words.push(&part.iter().collect::<String>(), &mut out));
            words.finish(&mut out);
            (out.join("|"), words.broken)
        };
        for by in [1, 3, 500] {
            for (text, spoken, broken) in [
                ("The kiln is lit. It holds 2.5 tons. Ask Dr. Pike", "The kiln is lit.|It holds 2.5 tons.|Ask Dr. Pike", false),
                ("**Two** things:\n- the `kiln`\n- the gate.\nDone", "Two things: - the kiln - the gate.|Done", false),
                ("Let me look. <function=run> <parameter=command> fleet seat list", "Let me look.", true),
                ("One moment. {\"command\": \"fleet seat list\"} Done.", "One moment.", true),
                ("<think>He wants the list.</think> Here.", "", true),
                ("Right. <func", "Right.", false),
                ("It is commit abcdef0123 now.", "It is commit now.", false),
            ] {
                assert_eq!(told(text, by), (spoken.to_owned(), broken), "{text} by {by}");
            }
        }
    }
}
