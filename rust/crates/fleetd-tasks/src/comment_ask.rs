
use fleetd_chat::{address, names};
use fleetd_infra::duty::Roster;
use std::collections::{BTreeMap, BTreeSet};

/// Common English words that never match as bare (un-`@`, un-hyphenated) seat names under permissive test rosters.
const NON_SEAT_WORDS: &[&str] = &[
    "a", "about", "after", "all", "an", "and", "answer", "answers", "any", "anyone", "anything",
    "are", "as", "ask", "asked", "asking", "at", "be", "been", "before", "brief", "by", "can",
    "cause", "change", "check", "could", "did", "do", "does", "done", "else", "everybody",
    "everyone", "evidence", "for", "found", "from", "he", "here", "how", "i", "if", "in", "is",
    "it", "keep", "kind", "lead", "left", "may", "me", "might", "must", "next", "no", "nobody",
    "none", "not", "note", "nothing", "now", "of", "ok", "on", "one", "or", "other", "owner",
    "probe", "proof", "question", "questions", "reason", "result", "review", "seen", "she",
    "should", "some", "someone", "something", "status", "test", "tests", "that", "the", "them",
    "then", "there", "they", "this", "to", "two", "update", "us", "verdict", "was", "we", "were",
    "what", "when", "where", "whether", "which", "who", "why", "will", "with", "would", "wrong",
    "yes", "you",
];

/// Lead words immediately before `ASK` / `ASKING` that mark a description or conditional note, not a live ask.
const GUARD_BEFORE_ASK: &[&str] = &[
    "about", "after", "before", "by", "can", "could", "don't", "dont", "either", "for", "if",
    "instead", "may", "must", "neither", "never", "not", "of", "or", "otherwise", "please",
    "probe", "rather", "should", "then", "to", "try", "unless", "until", "when", "while",
    "without", "would",
];

fn is_word_char(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' || c == '\'' }

/// Strip code spans/fences (via the chat door's `address::strip_code_spans`), single-line quotes
/// (keeping contractions like `don't`), and URLs so pasted logs and query strings never wake anyone.
fn strip_non_prose(text: &str) -> String {
    let chars: Vec<char> = address::strip_code_spans(text).chars().collect();
    let (n, mut out, mut i) = (chars.len(), String::with_capacity(text.len()), 0);
    while i < n {
        let c = chars[i];
        if c == '"' || (c == '\'' && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())) {
            let mut j = i + 1;
            while j < n && chars[j] != '\n' && chars[j] != c {
                j += if chars[j] == '\\' && j + 1 < n { 2 } else { 1 };
            }
            if j < n && chars[j] == c { out.push(' '); i = j + 1; continue; }
        }
        if c == 'h' {
            let tail: String = chars[i..n.min(i + 8)].iter().collect();
            if tail.starts_with("http://") || tail.starts_with("https://") {
                out.push(' ');
                while i < n && !chars[i].is_whitespace() { i += 1; }
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn split_sentences(line: &str) -> Vec<&str> {
    let (bytes, mut out, mut start, mut i) = (line.as_bytes(), Vec::new(), 0, 0);
    while i < bytes.len() {
        if matches!(bytes[i], b'.' | b'!' | b'?') && bytes.get(i + 1).is_some_and(u8::is_ascii_whitespace) {
            let piece = line[start..=i].trim();
            if !piece.is_empty() { out.push(piece); }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
            start = i;
        } else {
            i += 1;
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() { out.push(tail); }
    out
}

fn take_token(s: &str) -> Option<(&str, &str)> {
    let at = usize::from(s.starts_with('@'));
    let rest = &s[at..];
    if !rest.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) { return None; }
    let len = rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))).unwrap_or(rest.len());
    let trimmed = s[..at + len].trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
    (trimmed.len() > at).then_some((trimmed, &s[trimmed.len()..]))
}

fn strip_ci_word_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = s.split_at_checked(prefix.len())?;
    (head.eq_ignore_ascii_case(prefix) && (tail.is_empty() || tail.starts_with(char::is_whitespace)))
        .then(|| tail.trim_start())
}

fn strip_lead_tag(s: &str) -> Option<&str> {
    ["[ACT]", "[ASK]"].into_iter().find_map(|tag| strip_ci_word_prefix(s, tag))
}

fn skip_sep(mut s: &str) -> &str {
    loop {
        let before = s.len();
        s = s.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':'));
        if let Some(next) = strip_ci_word_prefix(s, "and").or_else(|| strip_ci_word_prefix(s, "or")) { s = next; }
        if s.len() == before { return s; }
    }
}

fn has_question_mark(sent: &str) -> bool {
    sent.split_whitespace().any(|w| {
        w.trim_end_matches(['"', '\'', ')'])
            .strip_suffix('?')
            .is_some_and(|b| b.ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '\'' | ')' | '"' | '*')))
    })
}

fn outside_parens(sent: &str) -> String {
    let mut depth = 0usize;
    sent.chars()
        .map(|c| match c {
            '(' => { depth += 1; ' ' }
            ')' => { depth = depth.saturating_sub(1); ' ' }
            _ if depth > 0 => ' ',
            _ => c,
        })
        .collect()
}

struct Scanner<'a, F> {
    author: String,
    aliases: &'a BTreeMap<String, String>,
    is_known: F,
    out: Vec<String>,
    seen: BTreeSet<String>,
    /// Whether rule B (`ASK`/`ASKING` directed at a seat) named anyone in the comment.
    asked_of: bool,
}

/// A name followed by a verb in the past tense is told of, not asked: it never wakes on its own.
const TOLD_OF: [&str; 8] = ["ruled", "said", "asked", "answered", "wrote", "told", "reported", "read"];

impl<F: FnMut(&str) -> bool> Scanner<'_, F> {
    fn resolve(&mut self, tok: &str, at: bool) -> Option<String> {
        let low = names::canonical(tok.trim_end_matches(['.', ',', ';', ':', '!', '?', ')']))?;
        if low.len() < 2 || !low.starts_with(|c: char| c.is_ascii_alphanumeric()) { return None; }
        if !at && !low.contains('-') && NON_SEAT_WORDS.contains(&low.as_str()) { return None; }
        (!fleetd_bones::seat_passes::lifecycle::same_seat(&low, &self.author, self.aliases) && (self.is_known)(&low))
            .then_some(low)
    }

    fn push(&mut self, tok: &str, at: bool) -> bool {
        let Some(seat) = self.resolve(tok, at) else { return false };
        if self.seen.insert(seat.clone()) { self.out.push(seat); }
        true
    }

    fn push_raw(&mut self, tok: &str) -> bool { self.push(tok, tok.starts_with('@')) }

    /// Rule A: `[ACT]` / `[ASK]` leads — chat door's `lead_act_fyi` / `lead_tokens` for `@`-addressed leads
    /// (respecting `[FYI]` scoping) plus bare seat names immediately beside a leading `[ACT]` / `[ASK]`.
    fn scan_lead_tags(&mut self, sent: &str) {
        for tok in address::lead_act_fyi(sent).0 { self.push(&tok, true); }
        let lead = address::lead_tokens(sent);
        if address::has_tag(&lead, "ASK") && !address::declared_fyi(sent) {
            for tok in address::addressed_tokens(&lead) { self.push(&tok, true); }
        }
        if let Some(mut rest) = strip_lead_tag(sent) {
            let mut first = true;
            while let Some((tok, next)) = take_token(if first { rest } else { skip_sep(rest) }) {
                first = false;
                if !self.push_raw(tok) { break; }
                rest = next;
            }
        } else if let Some((t1, after1)) = take_token(sent) {
            let (mut rest, mut t2) = (after1.trim_start(), None);
            let sep = skip_sep(rest);
            if sep.len() != rest.len() {
                if let Some((second, after2)) = take_token(sep) { t2 = Some(second); rest = after2.trim_start(); }
            }
            if strip_lead_tag(rest).is_some() {
                for tok in std::iter::once(t1).chain(t2) { self.push_raw(tok); }
            }
        }
    }

    /// Rule B: `ASK` / `ASKING` directed to a known seat (outside parens and conditional/meta guards).
    fn scan_ask_words(&mut self, sent: &str) {
        let chars: Vec<(usize, char)> = sent.char_indices().collect();
        let mut i = 0;
        while i < chars.len() {
            let (start, ch) = chars[i];
            if !ch.is_ascii_alphabetic() { i += 1; continue; }
            let prev_word = i > 0 && is_word_char(chars[i - 1].1);
            let mut j = i;
            while j < chars.len() && is_word_char(chars[j].1) { j += 1; }
            let end = chars.get(j).map_or(sent.len(), |&(b, _)| b);
            let word = &sent[start..end];
            i = j;
            let (is_ask, is_asking) = (word.eq_ignore_ascii_case("ask"), word.eq_ignore_ascii_case("asking"));
            if prev_word || (!is_ask && !is_asking) { continue; }
            self.asked_of = true;
            let (before, after) = (&sent[..start], &sent[end..]);
            if before.matches('(').count() > before.matches(')').count() { continue; }
            let before_low = before.to_ascii_lowercase();
            let has_word = |needle| before_low.split(|c: char| !is_word_char(c)).any(|w| w == needle);
            if has_word("if") || has_word("probe") || before_low.contains("when to ask") { continue; }
            let prev = before_low.rsplit(['\u{2014}', '\u{2013}']).next().unwrap_or("")
                .split(|c: char| !is_word_char(c)).rfind(|w| !w.is_empty());
            if prev.is_some_and(|w| GUARD_BEFORE_ASK.contains(&w)) { continue; }
            if is_ask && word != "ASK" && !before.trim().is_empty() { continue; }
            let after_ws = after.trim_start();
            let rest = ["of", "to", "from"].into_iter().find_map(|p| strip_ci_word_prefix(after_ws, p)).unwrap_or(after_ws);
            let Some((tok, after_tok)) = take_token(rest) else { continue };
            let tail = after_tok.trim_start();
            if strip_ci_word_prefix(tail, "only if").is_some() { continue; }
            if is_ask && word != "ASK" && !tail.starts_with(':') && !sent.contains('?') { continue; }
            if !self.push_raw(tok) { continue; }
            let chained = skip_sep(after_tok);
            if chained.len() != after_tok.len() {
                if let Some((tok2, _)) = take_token(chained) { self.push_raw(tok2); }
            }
        }
    }

    /// Rule C: `?` directed to a known seat — lead vocative, `@seat` via the chat door's `addressee_tokens`,
    /// or trailing vocative `, @?seat?`.
    fn scan_question(&mut self, sent: &str) {
        let lead_body = ["asked of", "question for", "question to"].into_iter().find_map(|p| strip_ci_word_prefix(sent, p));
        let (explicit, body) = (lead_body.is_some(), lead_body.unwrap_or(sent));
        if let Some((t1, after1)) = take_token(body) {
            let (mut sep_after, mut t2) = (after1, None);
            let ws = after1.trim_start();
            if let Some(r2) = strip_ci_word_prefix(ws, "or")
                .or_else(|| strip_ci_word_prefix(ws, "and"))
                .or_else(|| ws.strip_prefix(',').map(str::trim_start))
            {
                if let Some((second, a2)) = take_token(r2) {
                    if self.resolve(second, second.starts_with('@')).is_some() { t2 = Some(second); sep_after = a2; }
                }
            }
            let told_of = after1
                .split(|c: char| !is_word_char(c))
                .next()
                .is_some_and(|w| TOLD_OF.iter().any(|past| w.eq_ignore_ascii_case(past)));
            if !told_of
                && (explicit || t1.starts_with('@') || sep_after.trim_start().starts_with([':', ',', '\u{2014}', '\u{2013}', '-']))
                && self.push_raw(t1)
            {
                if let Some(t2) = t2 { self.push_raw(t2); }
            }
        }
        for tok in address::addressee_tokens(&outside_parens(sent)) { self.push(&tok, true); }
        if let Some((_, tail)) = sent.trim_end().strip_suffix('?').and_then(|s| s.rsplit_once(',')) {
            if let Some((tok, rest)) = take_token(tail.trim()) {
                if rest.trim().is_empty() { self.push_raw(tok); }
            }
        }
    }
}

/// Extract distinct roster seats (other than `author`) that `text` asks a question of, in order of appearance.
pub fn targets<F: FnMut(&str) -> bool>(
    text: &str,
    author: &str,
    aliases: &BTreeMap<String, String>,
    is_known: F,
) -> Vec<String> {
    let mut scan = Scanner {
        author: author.trim().to_ascii_lowercase(),
        aliases,
        is_known,
        out: Vec::new(),
        seen: BTreeSet::new(),
        asked_of: false,
    };
    let mut rule_b = Scanner {
        author: scan.author.clone(),
        aliases,
        is_known: &mut |_: &str| false,
        out: Vec::new(),
        seen: BTreeSet::new(),
        asked_of: false,
    };
    for line in strip_non_prose(text).lines().map(str::trim).filter(|l| !l.is_empty()) {
        for sent in split_sentences(line) {
            rule_b.scan_ask_words(sent);
            scan.scan_lead_tags(sent);
            scan.scan_ask_words(sent);
            if has_question_mark(sent) { scan.scan_question(sent); }
        }
    }
    // Rule B named its addressee: those alone are asked, and a name only told of wakes nobody.
    if !rule_b.out.is_empty() { return rule_b.out; }
    scan.out
}

fn snippet_of(note: &str) -> String {
    let flat = note
        .split_whitespace()
        .map(|word| word.strip_prefix('@').unwrap_or(word))
        .collect::<Vec<_>>()
        .join(" ");
    names::clip(&flat, 220)
}

/// Notify every known roster seat that `note` asks a question of on `id`, once each, wired
/// through the existing `fleet chat` machine DM path (`handoff::post_keyed_next`).
pub(crate) fn notify_targets(
    t: &crate::Tasks,
    roster: &dyn Roster,
    id: &str,
    by: &str,
    note: &str,
) -> Vec<String> {
    let aliases = fleetd_seats::record::current_names(t.root());
    let asked = targets(note, by, &aliases, |cand| roster.known(cand) == Some(true));
    if asked.is_empty() { return Vec::new(); }
    let snippet = snippet_of(note);
    let next_cmd = format!("fab task comment {id} '<your answer>'");
    asked
        .into_iter()
        .map(|target| {
            let digest = fleetd_infra::crypto::sha256_hex(
                format!("{id}\0{}\0{}\0{}", by.to_ascii_lowercase(), target, note.trim()).as_bytes(),
            );
            let key = format!("task-comment-ask:{id}:{target}:{}", &digest[..16]);
            let body = format!(
                "[ACT] {id}: {by} asked you in a comment: \"{snippet}\" \u{2014} answer with: {next_cmd}"
            );
            crate::handoff::post_keyed_next(t, &target, &body, &key, Some(&next_cmd))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known<'a>(seats: &'a [&'a str]) -> impl FnMut(&str) -> bool + 'a {
        move |cand| seats.iter().any(|s| s.eq_ignore_ascii_case(cand))
    }

    // danger: stuck: task comment asks must wake the named seat while mentions, quotes, and self-asks wake nobody
    #[test]
    fn detects_real_directed_asks_and_ignores_mentions_quotes_and_self() {
        let roster = [
            "seat-qwen", "lead-claude-next", "seat-codex", "seat-neon",
            "seat-expert", "seat-local", "seat-infra", "seat-land",
        ];
        let none = BTreeMap::new();
        for (by, text, want) in [
            ("seat-qwen", "STOPPING AND ASKING lead-claude-next, for the reason below.", &["lead-claude-next"][..]),
            ("seat-neon", "Asking @seat-expert whether to close or wait.", &["seat-expert"]),
            ("seat-local", "seat-neon: is the empty kind meant?", &["seat-neon"]),
            ("seat-codex", "seat-expert or seat-local: was the closed box such a one?", &["seat-expert", "seat-local"]),
            ("lead-claude-next", "ASK seat-infra: is a prj_ id a known one?", &["seat-infra"]),
            ("seat-qwen", "[ACT] @lead-claude-next please confirm.", &["lead-claude-next"]),
            ("seat-qwen", "@seat-codex [FYI] @lead-claude-next [ACT] confirm.", &["lead-claude-next"]),
            ("seat-expert", "Asked of seat-land: does the engine stop after the first refusal?", &["seat-land"]),
            ("seat-neon", "Should we ship this today, seat-codex?", &["seat-codex"]),
        ] {
            assert_eq!(targets(text, by, &none, known(&roster)), want, "({by}, {text:?})");
        }
        for (by, text) in [
            ("seat-qwen", "handed to lead-claude-next"),
            ("seat-qwen", "read by seat-codex"),
            ("seat-qwen", "SEEN: verified with lead-claude-next"),
            ("lead-claude-next", "STOPPING AND ASKING lead-claude-next"),
            ("seat-qwen", "SEEN: row said '[STANDING] @seat-expert [ACT] hello'"),
            ("seat-qwen", "SEEN: printed \"did you mean seat-neon?\""),
            ("seat-qwen", "SEEN: code `ASK seat-infra: hi?` and (ask seat-land)"),
            ("lead-claude-next", "ASK seat-land only if that wording does not fit."),
            ("seat-neon", "Audited before asking seat-expert to recount."),
            ("seat-expert", "when to ask: if moving fails, ask seat-land."),
            ("seat-qwen", "Check https://example.test/?seat-neon=1 for details."),
        ] {
            assert!(targets(text, by, &none, known(&roster)).is_empty(), "expected no target for ({by}, {text:?})");
        }
        let aliases = BTreeMap::from([("old-lead".to_owned(), "lead-claude-next".to_owned())]);
        assert!(targets("STOPPING AND ASKING lead-claude-next", "old-lead", &aliases, known(&roster)).is_empty());
        assert!(targets("Asking whether it works. Note: is this done?", "seat-qwen", &none, |_| true).is_empty());
    }

    #[test]
    fn the_quoted_piece_holds_no_at_of_any_named_seat() {
        let note = "ASKING @seat-expert and @seat-neon: which of the two cures the wall? @seat-local reads it too.";
        let quoted = snippet_of(note);
        assert!(quoted.contains("seat-expert") && quoted.contains("seat-neon"), "the names are still quoted: {quoted:?}");
        assert!(!quoted.contains('@'), "no name keeps its @ sigil in the quoted piece: {quoted:?}");
        // Who is asked is what `targets` says, unchanged by the clip.
        let roster = ["seat-expert", "seat-neon", "seat-local"];
        assert_eq!(
            targets(note, "seat-qwen", &BTreeMap::new(), known(&roster)),
            ["seat-expert", "seat-neon"].to_vec()
        );
    }
}
