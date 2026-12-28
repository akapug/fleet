//! Whether a row passes on an order as the owner's word. The post door asks [`relayed`] of a row that goes to a
//! seat of another project, and `ownerproof::relay_refusal` looks up the record the row names.
//!
//! Only a clause that OPENS with him and hands over what he wants done is one: "<owner>'s word: ...", "<owner> says you ...",
//! "<owner> wants ... your ...". Talk about him ("as <owner> asked", "<owner>'s words are on the row", "until <owner> says so"),
//! a denial ("not <owner>'s word") and what stands inside quotes or backticks is none. Words alone, no record and no setting.

/// Stands for a quoted span.
const QUOTE: char = '\u{1}';
const NOUNS: &[&str] = &["word", "words", "order", "orders", "call", "ruling", "decision", "instruction", "instructions", "request"];
const OWN: &[&str] = &["own", "new", "latest", "standing", "direct"];
const SAYS: &[&str] = &["says", "said", "asks", "asked", "orders", "ordered", "ruled", "decided", "told", "wrote"];
const ORDERS: &[&str] = &["orders", "ordered"];
const WANTS: &[&str] = &["wants", "needs"];
/// When he said it, or to whom it is passed on: may stand between him and what he said.
const WHEN: &[&str] = &[
    "of", "at", "on", "from", "in", "just", "now", "also", "today", "tonight", "yesterday", "here", "again", "this", "last", "evening",
    "morning", "night", "am", "pm", "pt", "utc", "relayed", "passed", "for", "to", "you", "all", "everyone", "verbatim", "below",
];
/// A clause may open after one of these.
const OPENERS: &[&str] = &["and", "that", "because", "since", "but", "note", "fyi", "also"];
/// He is the source: "per <owner>: ...", "on <owner>'s word: ...".
const SOURCE: &[&str] = &["per", "from", "by", "on"];
/// "<owner>'s word of ten o'clock: followed" passes nothing on.
const HEARD: &[&str] = &["followed", "done", "noted", "clear", "understood", "agreed", "kept"];
/// An order opens with one of these: "<owner> says hold off".
const DO: &[&str] = &[
    "hold", "stop", "keep", "go", "do", "don't", "dont", "use", "wait", "start", "drop", "leave", "no", "never", "always", "run", "put",
    "move", "make", "finish", "pause", "land", "merge", "ship", "skip", "delete", "cancel", "switch", "give", "take", "turn", "push",
];
/// Whom an order is for.
const YOU: &[&str] = &["you", "your", "everyone", "every seat", "all seats"];
/// The most sentences a "<owner> wants ..." is read with to find whom it is for.
const NEAR: usize = 2;

/// `text` lowered, its quoted and backticked spans each one [`QUOTE`].
pub(crate) fn unquoted(text: &str) -> String {
    let chars: Vec<char> = text.chars().map(|c| if c == '\u{2019}' { '\'' } else { c }).collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let word_before = i > 0 && chars[i - 1].is_alphanumeric();
        let close = match chars[i] {
            '"' => Some('"'),
            '`' => Some('`'),
            '\u{201c}' => Some('\u{201d}'),
            '\'' if !word_before => Some('\''),
            _ => None,
        };
        let ends = |n: &usize| Some(chars[*n]) == close && (chars[*n] != '\'' || !chars.get(n + 1).is_some_and(|c| c.is_alphanumeric()));
        let end = close.and_then(|_| (i + 1..chars.len()).take_while(|n| chars[*n] != '\n').find(ends));
        match end {
            Some(end) => {
                out.push(' ');
                out.push(QUOTE);
                out.push(' ');
                i = end + 1;
            }
            None => {
                out.extend(chars[i].to_lowercase());
                i += 1;
            }
        }
    }
    out
}

/// The sentences of `text`: a stop before a space ends one, and so does a line.
pub(crate) fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut from = 0;
        for (at, c) in line.char_indices() {
            if matches!(c, '.' | '!' | '?' | ';') && line[at + 1..].starts_with(char::is_whitespace) {
                out.push(&line[from..=at]);
                from = at + 1;
            }
        }
        out.push(&line[from..]);
    }
    out.retain(|s| !s.trim().is_empty());
    out
}

fn bare(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric() && c != QUOTE)
}

/// How a clause opens with him.
#[derive(Clone, Copy)]
struct Opening {
    /// A "per" or an "on" stands before him.
    source: bool,
    /// Nothing but tags and the names the row is addressed to stands before him in the row.
    first: bool,
}

/// The clause that opens where `lead` ends, if one does. `role`: he is named only "owner", which without its "the" is a column
/// in a count ("by owner: ...").
fn opens(lead: &str, role: bool) -> Option<Opening> {
    if lead.ends_with(['@', '#', '/']) {
        return None;
    }
    let mut untagged = String::new();
    let mut deep = 0usize;
    for c in lead.chars() {
        match c {
            '[' => deep += 1,
            ']' => deep = deep.saturating_sub(1),
            _ if deep == 0 => untagged.push(c),
            _ => {}
        }
    }
    let mut words: Vec<&str> = untagged.split_whitespace().filter(|w| !w.starts_with('@')).collect();
    let the = words.last() == Some(&"the");
    if the {
        words.pop();
    }
    let source = words.last().is_some_and(|w| SOURCE.contains(w));
    if source {
        words.pop();
    }
    let open = words.last().is_none_or(|w| w.ends_with(':') || OPENERS.contains(w) || matches!(*w, "fyi," | "also," | "note,"));
    (open && !(role && source && !the)).then_some(Opening { source, first: words.is_empty() })
}

/// What follows him in his sentence, word by word, what stands in brackets left out.
fn following(rest: &str) -> Vec<&str> {
    let mut deep = 0usize;
    let mut out = Vec::new();
    for word in rest.split_whitespace() {
        let (open, close) = (word.matches('(').count(), word.matches(')').count());
        let inside = deep > 0 || word.starts_with('(');
        deep = (deep + open).saturating_sub(close);
        if !inside {
            out.push(word);
        } else if deep == 0 && word.ends_with(':') {
            out.push(":");
        }
    }
    out
}

fn is_when(word: &str) -> bool {
    let word = bare(word);
    word.is_empty() || WHEN.contains(&word) || word.contains(|c: char| c.is_ascii_digit())
}

/// Whether `words` come to a colon with something behind it, past nothing but when he said it and to whom.
fn colon(words: &[&str]) -> bool {
    for (n, word) in words.iter().enumerate() {
        if word.ends_with(':') && (n == 0 || is_when(word)) {
            return words.get(n + 1).is_some_and(|w| !HEARD.contains(&bare(w)));
        }
        if !is_when(word) {
            return false;
        }
    }
    false
}

fn told(rest: &str, opening: Opening, near: &str, private: bool) -> bool {
    let words = following(rest.strip_prefix("'s").unwrap_or(rest));
    if rest.starts_with("'s") {
        let own = words.iter().take_while(|w| OWN.contains(w)).count();
        let words = &words[own..];
        let Some(noun) = words.first().filter(|w| NOUNS.contains(&bare(w))) else { return false };
        if noun.ends_with(':') {
            return words.len() > 1;
        }
        let after = &words[1..];
        let past = after.iter().take_while(|w| is_when(w) && !w.ends_with(':')).count();
        let is = after.get(past).is_some_and(|w| matches!(*w, "is" | "was"));
        return colon(after) || (is && after.get(past + 1).is_some_and(|w| matches!(*w, "that" | "to") || w.contains(QUOTE)));
    }
    if opening.source {
        return rest.starts_with(':') && !words.is_empty() || colon(&words);
    }
    let past = words.iter().take_while(|w| is_when(w) && !w.ends_with(':')).count();
    let Some(verb) = words.get(past).map(|w| bare(w)) else { return false };
    let after = &words[past + 1..];
    let first = after.first().map_or("", |w| bare(w));
    if WANTS.contains(&verb) {
        let own = matches!(first, "" | "to" | "me" | "no") || (first == "a" && after.get(1).is_some_and(|w| bare(w) == "word"));
        let mine = [" so i ", " i plan ", " i am ", " i will "].iter().any(|m| near.contains(m));
        let yours = YOU.iter().any(|y| has(near, y)) || has(near, "please") || near.split(['.', ',', ':']).any(|c| c.split_whitespace().next().is_some_and(|w| DO.contains(&w)));
        return !own && (yours || ((private || opening.first) && !mine));
    }
    if !SAYS.contains(&verb) {
        return false;
    }
    let past = after.iter().take_while(|w| is_when(w) && !matches!(bare(w), "to" | "for" | "you" | "everyone" | "all") && !w.ends_with(':')).count();
    let to = after.iter().skip(past).map(|w| bare(w)).find(|w| !matches!(*w, "that" | "to" | "for")).unwrap_or("");
    // "<owner> asked to go on": of whom he asked it is not said, so in a room it is talk.
    let named = after.get(past).is_some_and(|w| bare(w) == "to") && !matches!(to, "me" | "") && (private || !verb.starts_with("ask"));
    words[words.len() - after.len() - 1].ends_with(':') && !after.is_empty()
        || ORDERS.contains(&verb) && !to.is_empty()
        || colon(after)
        || after.first().is_some_and(|w| DO.contains(&bare(w)))
        || named
        || matches!(to, "you" | "everyone")
}

fn has(text: &str, word: &str) -> bool {
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '-');
    text.match_indices(word).any(|(at, w)| edge(text[..at].chars().next_back()) && edge(text[at + w.len()..].chars().next()))
}

/// The sentence of `text` that passes on an order as the word of one of `names` (his names, lowered; "owner" always is one).
/// `private`: the row is a private message, so what he "wants" is wanted of its reader.
pub(crate) fn relayed(text: &str, names: &[String], private: bool) -> Option<String> {
    let low = unquoted(text);
    let all = sentences(&low);
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '/'));
    for (n, sentence) in all.iter().enumerate() {
        for name in names.iter().map(String::as_str).filter(|n| !n.is_empty() && *n != "owner").chain(["owner"]) {
            for (at, him) in sentence.match_indices(name) {
                let (lead, rest) = (&sentence[..at], &sentence[at + him.len()..]);
                if !edge(lead.chars().next_back()) || !edge(rest.chars().next()) {
                    continue;
                }
                let near = format!(" {} {} ", rest, all[n + 1..].iter().take(NEAR - 1).copied().collect::<Vec<_>>().join(" "));
                let opening = opens(lead, him == "owner").map(|o| Opening { first: o.first && n == 0, ..o });
                if opening.is_some_and(|opening| told(rest, opening, &near, private)) {
                    return Some(sentence.replace(QUOTE, "\"...\"").split_whitespace().collect::<Vec<_>>().join(" "));
                }
            }
        }
    }
    None
}
