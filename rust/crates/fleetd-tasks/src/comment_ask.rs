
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
const TOLD_OF: [&str; 11] = [
    "ruled", "said", "asked", "answered", "wrote", "told", "reported", "read", "settled",
    "confirmed", "dropped",
];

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

    fn scan_waiting_on(&mut self, sent: &str) {
        let low_sent = sent.to_ascii_lowercase();
        if low_sent.trim_start().starts_with("seen:") {
            return;
        }
        let bytes = sent.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'@' || (i > 0 && is_word_char(bytes[i - 1] as char)) {
                i += 1;
                continue;
            }
            let Some((tok, after_tok)) = take_token(&sent[i..]) else {
                i += 1;
                continue;
            };
            let before = &sent[..i];
            i += tok.len();
            let next_word = after_tok
                .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | ';'))
                .split(|c: char| !is_word_char(c))
                .next()
                .unwrap_or("");
            if TOLD_OF.iter().any(|past| next_word.eq_ignore_ascii_case(past)) {
                continue;
            }
            let before_low = before.to_ascii_lowercase();
            let before_words: Vec<&str> = before_low
                .split(|c: char| !is_word_char(c))
                .filter(|w| !w.is_empty())
                .collect();
            if before_words.contains(&"if") || before_words.contains(&"unless") {
                continue;
            }
            let negated_wait = before_low.contains("not waiting")
                || before_low.contains("no longer waiting")
                || before_low.contains("was waiting")
                || before_low.contains("were waiting")
                || before_low.contains("already settled");
            if negated_wait {
                continue;
            }
            let wait_before = before_low.contains("awaiting")
                || before_low.contains("waiting on")
                || before_low.contains("waiting for")
                || before_low.contains("waits on")
                || before_low.contains("waits for")
                || before_low.contains("blocked on");
            let for_seat_to = before_words.last().copied() == Some("for")
                && next_word.eq_ignore_ascii_case("to");
            let verdict_after = after_tok
                .to_ascii_lowercase()
                .split(|c: char| !is_word_char(c))
                .filter(|w| !w.is_empty())
                .take(6)
                .any(|w| matches!(w, "verdict" | "decision" | "ruling" | "disposition" | "approval"));
            let negated_owed = ["not owed", "n't owed", "never owed", "not owe", "n't owe", "never owe", "no longer", "nothing is"]
                .iter()
                .any(|w| before_low.contains(w));
            let owed_near = !negated_owed
                && (before_words.contains(&"owed") || before_words.contains(&"owes")
                    || ["owed", "owes"].iter().any(|w| next_word.eq_ignore_ascii_case(w)));
            if wait_before || for_seat_to || verdict_after || owed_near {
                self.push(tok, true);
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
            scan.scan_waiting_on(sent);
        }
    }
    // Rule B named its addressee: those alone are asked, and a name only told of wakes nobody.
    if !rule_b.out.is_empty() { return rule_b.out; }
    scan.out
}

const OWED_TO_YOU_RUNS: [&[&str]; 5] = [&["owed", "to", "you"], &["owed", "you"], &["waits", "for", "you"], &["waiting", "for", "you"], &["waiting", "on", "you"]];

pub fn owed_to_you(text: &str) -> bool {
    strip_non_prose(text)
        .lines()
        .map(str::trim)
        .filter(|l| !l.to_ascii_lowercase().starts_with("seen:"))
        .filter(|l| {
            // A sentence saying the work is NOT owed to the reader says nothing.
            !["not owed", "n't owed", "never owed", "no longer", "nothing is", "nobody"]
                .iter()
                .any(|w| l.to_ascii_lowercase().contains(w))
        })
        // Whole word runs: `showed you`, `sent the sha to you`, `up to you` and `depends on you` owe nothing.
        .any(|l| {
            let words: Vec<&str> = l.split(|c: char| !is_word_char(c)).filter(|w| !w.is_empty()).collect();
            OWED_TO_YOU_RUNS.iter().any(|run| words.windows(run.len()).any(|w| w.iter().enumerate().all(|(i, x)| x.eq_ignore_ascii_case(run[i]))))
        })
}

pub fn owed_seats<F: FnMut(&str) -> bool>(
    text: &str,
    author: &str,
    aliases: &BTreeMap<String, String>,
    owner: Option<&str>,
    mut is_known: F,
) -> Vec<String> {
    // The roster check is made before `targets` takes `is_known` with it.
    let owner = owner.map(str::trim).filter(|o| !o.is_empty());
    let owner_known = owner.is_some_and(|o| is_known(o));
    let mut asked = targets(text, author, aliases, is_known);
    let Some(owner) = owner else { return asked };
    if owed_to_you(text) && owner_known && !fleetd_bones::seat_passes::lifecycle::same_seat(owner, author, aliases) {
        let low = owner.to_ascii_lowercase();
        if !asked.iter().any(|a| a == &low) {
            asked.push(low);
        }
    }
    asked
}

fn snippet_of(note: &str) -> String {
    let flat = note
        .split_whitespace()
        .map(|word| word.strip_prefix('@').unwrap_or(word))
        .collect::<Vec<_>>()
        .join(" ");
    names::clip(&flat, 220)
}

pub(crate) fn notify_comment(
    t: &crate::Tasks,
    roster: &dyn Roster,
    row: &crate::record::Row,
    id: &str,
    by: &str,
    note: &str,
    machine: bool,
) -> Vec<String> {
    let aliases = fleetd_seats::record::current_names(t.root());
    let asked = owed_seats(note, by, &aliases, row.get("owner").and_then(serde_json::Value::as_str), |cand| roster.known(cand) == Some(true));
    let snippet = snippet_of(note);
    let mut lines: Vec<String> = if asked.is_empty() {
        Vec::new()
    } else {
        asked
            .iter()
            .map(|target| {
                let is_guest = fleetd_seats::duty::is_guest(t.root(), target);
                let next_cmd = if is_guest {
                    format!("fleet task comment {id}")
                } else {
                    format!("fab task comment {id} '<your answer>'")
                };
                let digest = fleetd_infra::crypto::sha256_hex(
                    format!("{id}\0{}\0{}\0{}", by.to_ascii_lowercase(), target, note.trim()).as_bytes(),
                );
                let key = format!("task-comment-ask:{id}:{target}:{}", &digest[..16]);
                let body = if is_guest {
                    format!(
                        "[ACT] {id}: {by} asked you in a comment: \"{snippet}\" \u{2014} answer with: {next_cmd} (text on stdin)"
                    )
                } else {
                    format!(
                        "[ACT] {id}: {by} asked you in a comment: \"{snippet}\" \u{2014} answer with: {next_cmd}"
                    )
                };
                crate::handoff::post_keyed_next(t, target, &body, &key, Some(&next_cmd))
            })
            .collect()
    };
    lines.extend(tell_workers_of_comment(t, row, id, by, &snippet, machine, &aliases, &asked));
    lines.extend(tell_no_cure(t, row, id, by, note, &aliases));
    lines
}

fn tell_no_cure(
    t: &crate::Tasks,
    row: &crate::record::Row,
    id: &str,
    by: &str,
    note: &str,
    aliases: &BTreeMap<String, String>,
) -> Vec<String> {
    if crate::record::closed(row) || !crate::brief::no_cure_verdict(note) {
        return Vec::new();
    }
    let owner = crate::record::owner_of(row);
    // No owner to tell, or the owner said it: the owner never tells itself.
    if owner.is_empty() || fleetd_bones::seat_passes::lifecycle::same_seat(owner, by, aliases) {
        return Vec::new();
    }
    if !crate::actuator::is_project_lead_with_aliases(t.root(), crate::verbs::tagged_project(row), by, aliases) {
        return Vec::new();
    }
    let digest = fleetd_infra::crypto::sha256_hex(format!("{id}\0{}\0{}", by.to_ascii_lowercase(), note.trim()).as_bytes());
    let key = format!("task-no-cure:{id}:{}", &digest[..16]);
    let snippet = snippet_of(note);
    let body = format!(
        "[ACT] {id}: {by} ended this row (\"{snippet}\") — close it with that comment as the reason: `fab task close {id} --because \"<why>\"`, or withdraw; it is held and offered to nobody."
    );
    let next = format!("fab task close {id}");
    vec![crate::handoff::post_keyed_next(t, owner, &body, &key, Some(&next))]
}

/// Highest non-beacon delivery cursor byte offset for `owner` in `room` across seat-wide and
/// session-scoped cursors; `0` when unread. Keying owner comment notices to `(id, read_off)`
/// collapses multiple comments in a row into one unread DM line while still delivering a fresh
/// notice after the owner reads the earlier one.
fn owner_read_off(store: &fleetd_chat::store::ChatStore, room: &str, owner: &str) -> i64 {
    let want_room = fleetd_chat::store::slug(room);
    let want_seat = fleetd_chat::store::seat_key(owner);
    let Ok(entries) = std::fs::read_dir(fleetd_chat::cursor::cursor_dir(store)) else {
        return 0;
    };
    let mut best: i64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(parsed) = fleetd_chat::cursor::parse_cursor_path(&path) else {
            continue;
        };
        if parsed.beacon || parsed.room != want_room || parsed.seat_key != want_seat {
            continue;
        }
        if let (Some(cur), None) = fleetd_chat::cursor::checked(
            store,
            room,
            owner,
            parsed.session_key.as_deref(),
            false,
        ) {
            if let Some(off) = cur.get("off").and_then(serde_json::Value::as_i64) {
                best = best.max(off);
            }
        }
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn tell_workers_of_comment(
    t: &crate::Tasks,
    row: &crate::record::Row,
    id: &str,
    by: &str,
    snippet: &str,
    machine: bool,
    aliases: &BTreeMap<String, String>,
    already_asked: &[String],
) -> Vec<String> {
    if machine || crate::record::closed(row) {
        return Vec::new();
    }
    let store = t.chat_store();
    let settings = store.settings();
    if fleetd_chat::store::is_service_name(&settings, by) {
        return Vec::new();
    }
    let mut recipients: Vec<(String, bool)> = Vec::new();
    let already_covered = |recipients: &[(String, bool)], seat: &str| {
        let seat = seat.trim();
        seat.is_empty()
            || seat.eq_ignore_ascii_case("unowned")
            || fleetd_chat::store::is_service_name(&settings, seat)
            || fleetd_bones::seat_passes::lifecycle::same_seat(seat, by, aliases)
            || already_asked
                .iter()
                .any(|target| fleetd_bones::seat_passes::lifecycle::same_seat(seat, target, aliases))
            || recipients
                .iter()
                .any(|(have, _)| fleetd_bones::seat_passes::lifecycle::same_seat(have, seat, aliases))
    };
    let push_recipient = |recipients: &mut Vec<(String, bool)>, seat: &str, is_owner: bool| {
        if already_covered(recipients, seat) {
            return;
        }
        let trimmed = seat.trim();
        let target = aliases
            .get(&trimmed.to_ascii_lowercase())
            .map(String::as_str)
            .unwrap_or(trimmed);
        if recipients
            .iter()
            .any(|(have, _)| fleetd_bones::seat_passes::lifecycle::same_seat(have, target, aliases))
        {
            return;
        }
        recipients.push((target.to_owned(), is_owner));
    };

    push_recipient(&mut recipients, crate::record::owner_of(row), true);

    let now = crate::clock::now();
    if let Ok(grants) = crate::custody::read_grants_raw_arc(t.root()) {
        if !grants.is_empty() {
            let mut cache = crate::resident::lanefill::StandingLaneCache::default();
            for (_, holder) in crate::resident::lanefill::blocking_lanes_for_row(t.root(), &grants, now, id, None, &mut cache) {
                push_recipient(&mut recipients, &holder, false);
            }
        }
    }

    // 3a. Every seat with a living headless helper pane on `id`.
    let front = t.root().join("fleetd-front");
    let state_root = if front.join("headless").is_dir() { front.as_path() } else { t.root() };
    if let Ok(snap) = fleetd_seats::duty::HeadlessSnapshot::read(t.root(), state_root) {
        for helper in snap.helpers(None) {
            if crate::record::normalize_id(&helper.row).as_deref() == Some(id) {
                push_recipient(&mut recipients, &helper.seat, false);
            }
        }
    }

    // 3b. Every seat with a running in-app helper on `id` (from its fresh stopguard-slots memo).
    let vals = crate::resident::values_arc(t.root());
    let slots = crate::lane_census::slots_dir(t.root(), &vals);
    if let Ok(entries) = std::fs::read_dir(&slots) {
        let mut seats: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let fname = entry.file_name();
                let stem = fname.to_str()?.strip_prefix("stopguard-slots-")?.strip_suffix(".json")?;
                if stem.is_empty() { return None; }
                let seat = fleetd_infra::filecache::read_bounded(&entry.path(), 65_536)
                    .ok()
                    .and_then(|bytes| fleetd_infra::json::decode::<serde_json::Value>(&bytes).ok())
                    .and_then(|v| v.get("seat").and_then(serde_json::Value::as_str).map(str::to_owned))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| stem.to_owned());
                Some(seat)
            })
            .collect();
        seats.sort();
        for seat in seats {
            if already_covered(&recipients, &seat) {
                continue;
            }
            if crate::lane_census::living_in_app_helper_rows(t.root(), &seat, now, None)
                .is_ok_and(|rows| rows.iter().any(|k| fleetd_infra::helperplaces::split_row_key(k).0 == id))
            {
                push_recipient(&mut recipients, &seat, false);
            }
        }
    }

    recipients
        .into_iter()
        .map(|(target, is_owner)| {
            let next_cmd = if fleetd_seats::duty::is_guest(t.root(), &target) {
                format!("fleet task show {id}")
            } else {
                format!("fab task show {id}")
            };
            let body = format!("[FYI] {id}: {by} commented: \"{snippet}\" \u{2014} read with: {next_cmd}");
            let raw_room = fleetd_chat::store::dm_room(&target);
            let room = store.resolve_dm_target(&raw_room).unwrap_or(raw_room);
            let off = owner_read_off(&store, &room, &target);
            let key = if is_owner {
                format!("task-comment-owner:{id}:{off}")
            } else {
                format!("task-comment-worker:{id}:{}:{off}", target.to_ascii_lowercase())
            };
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
            ("seat-neon", "- ASK_OWNER (5, 1 line each for @lead-claude-next to tell the owner):", &["lead-claude-next"]),
            ("seat-neon", "Row stays open solely for the 5 items awaiting the owner's answers via @lead-claude-next.", &["lead-claude-next"]),
            ("seat-neon", "Remaining to close: (1) @lead-claude-next / owner verdict on the 5 items.", &["lead-claude-next"]),
            ("seat-neon", "Waiting on @seat-expert before closing.", &["seat-expert"]),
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
            ("seat-qwen", "Read by @seat-codex."),
            ("seat-qwen", "SEEN: @lead-claude-next settled the waiting edits."),
            ("seat-qwen", "@seat-expert ruled at 3:05 AM PT that the gate stays."),
        ] {
            assert!(targets(text, by, &none, known(&roster)).is_empty(), "expected no target for ({by}, {text:?})");
        }
        let aliases = BTreeMap::from([("old-lead".to_owned(), "lead-claude-next".to_owned())]);
        assert!(targets("STOPPING AND ASKING lead-claude-next", "old-lead", &aliases, known(&roster)).is_empty());
        assert!(targets("Asking whether it works. Note: is this done?", "seat-qwen", &none, |_| true).is_empty());
    }

    #[test]
    fn an_owed_comment_reaches_the_seat_it_names() {
        let roster = ["fleet-demomc", "seat-expert", "seat-neon"];
        let none = BTreeMap::new();
        // The comment names the seat as the one owed: it wakes.
        assert_eq!(
            owed_seats("task/27041 is owed to @fleet-demomc to close it.", "seat-neon", &none, Some("seat-expert"), known(&roster)),
            ["fleet-demomc".to_owned()]
        );
        // It says the debt is the reader's without naming them: the row's own owner carries it.
        assert_eq!(
            owed_seats("Read clean at 11:53 PM PT; it is owed to you.", "seat-expert", &none, Some("fleet-demomc"), known(&roster)),
            ["fleet-demomc".to_owned()]
        );
        // A `SEEN:` line reports what was read and owes nothing; an unknown owner is not invented; the author
        // never owes themselves.
        assert!(owed_seats("SEEN: it is owed to you.", "seat-expert", &none, Some("fleet-demomc"), known(&roster)).is_empty());
        assert!(owed_seats("it is owed to you.", "seat-expert", &none, Some("seat-nobody"), known(&roster)).is_empty());
        assert!(owed_seats("it is owed to you.", "fleet-demomc", &none, Some("fleet-demomc"), known(&roster)).is_empty());
        assert!(targets("Read by @seat-expert.", "seat-neon", &none, known(&roster)).is_empty());
        // A comment saying the work is NOT owed to the seat wakes nobody, and a word that merely holds "owed"
        // (`followed`, `showed`, `allowed`, `borrowed`) names nothing that is owed.
        for text in [
            "The fix is not owed to @seat-expert.",
            "Read by seat-a, followed by @seat-codex.",
            "@seat-expert showed the log and nothing is owed.",
        ] {
            assert!(targets(text, "seat-neon", &none, known(&roster)).is_empty(), "({text:?})");
        }
        // A sentence saying the debt is not the reader's says nothing.
        assert!(!owed_to_you("it is not owed to you."));
        assert!(!owed_to_you("I showed you the log."));
        assert!(!owed_to_you("I sent the sha to you."));
        assert!(!owed_to_you("it is up to you."));
        assert!(!owed_to_you("it depends on you."));
        assert!(owed_to_you("it is owed to you."));
        assert!(owed_to_you("this waits for you."));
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
