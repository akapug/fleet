//! The MELD OUTCOME block's grammar (gen3 fleetd/meldblock.py): one line, or a refusal naming what it lacks. The agreement
//! record (agreement.rs) and the meld door judge rows of them.
//!
//! Provenance: gen4's rust/crates/fleetd-chat/src/meldblock.rs at gen3 dd698074 (ledger gen4_rs row: keep_whole), synced to
//! gen3 dd698074's meldblock.py (FINDINGS' placeholder `zero`; a missing field is named in capitals, as the refusal prints it).
//! `casefold()` is `to_lowercase` (identical for ASCII).

use std::collections::BTreeMap;
use fleetd_infra::text::repr as py_repr;

pub const OUTCOME_HEAD: &str = "MELD OUTCOME";
pub const OUTCOME_LINE: &str = "MELD OUTCOME: AGREED|SPLIT|RESEARCH | BAR: <harms> | FALSIFIERS: <class>; ... | FINDINGS: <id>=<disposition>; ... | TIP: <full sha or design or project/N> | NEXT: <next action>";
pub const NO_BLOCK: &str = "no MELD OUTCOME block";

const BAR_FIELDS: [&str; 4] = ["BAR", "FINDINGS", "TIP", "NEXT"];
const OUTCOME_FIELDS: [&str; 5] = ["BAR", "FINDINGS", "TIP", "NEXT", "FALSIFIERS"];
const OUTCOME_WORDS: [&str; 3] = ["AGREED", "SPLIT", "RESEARCH"];
const FINDING_DISPOSITIONS: [&str; 4] = ["cured-in-patch", "inside-bar", "note", "refuted"];
const NO_FALSIFIER: [&str; 7] = ["none", "n/a", "na", "-", "nil", "tbd", "?"];
const NO_FINDING: [&str; 6] = ["none", "n/a", "na", "-", "nil", "zero"];

/// Python `str.isspace()` as `re`'s `\s` sees it here: Unicode whitespace plus
/// the C0 separators U+001C..U+001F (the approximation meld.rs documents).
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()`.
pub fn py_trim(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// `str.split()` — runs of whitespace, no empty fields.
pub fn py_split(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in s.char_indices() {
        if is_py_space(c) {
            if let Some(st) = start.take() {
                out.push(&s[st..i]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

/// `" ".join(str.split())` — the whitespace-normalized spelling.
pub fn joined(s: &str) -> String {
    py_split(s).join(" ")
}

fn is_word_c(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// `_FULL_SHA.fullmatch` — 40 or 64 lowercase hex.
fn full_sha(tip: &str) -> bool {
    (tip.len() == 40 || tip.len() == 64)
        && tip.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_proj_body(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
}

/// `_PROJECT_ROW.fullmatch` — `[a-z0-9][a-z0-9._-]{0,63}/[1-9][0-9]*`.
pub fn is_project_row(value: &str) -> bool {
    let Some((name, num)) = value.split_once('/') else { return false };
    let (nb, db) = (name.as_bytes(), num.as_bytes());
    !nb.is_empty()
        && name.chars().count() <= 64
        && (nb[0].is_ascii_lowercase() || nb[0].is_ascii_digit())
        && nb.iter().all(|&b| is_proj_body(b))
        && !db.is_empty()
        && db[0] != b'0'
        && db.iter().all(|b| b.is_ascii_digit())
}

/// `code_tip(value)`: the full code SHA, or None.
pub fn code_tip(value: Option<&str>) -> Option<String> {
    let tip = value.unwrap_or("").trim().to_lowercase();
    full_sha(&tip).then_some(tip)
}

/// `outcome_tip(value)`: canonical TIP identity; None for malformed wire data.
pub fn outcome_tip(value: Option<&str>) -> Option<String> {
    let tip = value.unwrap_or("").trim().to_lowercase();
    (tip == "design" || is_project_row(&tip) || full_sha(&tip)).then_some(tip)
}

/// `shlex.quote` (POSIX mode): safe strings pass; the rest single-quote with
/// the `'"'"'` close/reopen idiom.
pub fn shlex_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// `review_next(reviewers, tip)`.
fn review_next(reviewers: &[String], tip: &str) -> String {
    let mut sorted = reviewers.to_vec();
    sorted.sort();
    format!("{} reads {}", sorted.join(","), tip)
}

/// NEXT of a close whose room names no reviewers: nobody is owed a read of the tip.
pub const NO_READER: &str = "none";

/// NEXT left off is the room's: its reviewers read the tip, or [`NO_READER`] in a room that names none. The printed recipe
/// spells `--next` only for reviewers, so the door derives the same words from the same room and accepts the recipe as
/// printed (gen3 refused its own recipe here with exit 2: agree_usage named a --next the room could not supply).
pub fn room_next(reviewers: &[String], tip: &str) -> String {
    if reviewers.is_empty() {
        NO_READER.to_string()
    } else {
        review_next(reviewers, tip)
    }
}

/// `agree_command(room, tip, author, reviewers)` =
/// `AGREE_RECIPE % (room, tip, " --author" if author else "", nxt)`.
pub fn agree_command(room: &str, tip: &str, author: bool, reviewers: &[String]) -> String {
    let nxt = if reviewers.is_empty() { String::new() } else { format!(" --next {}", shlex_quote(&review_next(reviewers, tip))) };
    let author_part = if author { " --author" } else { "" };
    format!("fleet chat meld agree {room} {tip}{author_part} --bar 'main no redder' --falsifiers 'unit tests' --findings none{nxt}")
}

/// A parsed outcome block / INVALID projection: the fields `parse_outcome`
/// returns, as a string map (every value a string, as in Python).
pub type Outcome = BTreeMap<String, String>;

fn outcome_get<'a>(out: &'a Outcome, key: &str) -> Option<&'a str> {
    out.get(key).map(|s| s.as_str())
}

/// `_DONE_TAIL.sub("", text)` — `(?:\s*\[DONE\])+\s*$`: trailing DONE markers.
fn strip_done_tail(text: &str) -> String {
    let mut end = text.len();
    loop {
        // trim trailing whitespace
        while end > 0 {
            let c = text[..end].chars().next_back().unwrap();
            if is_py_space(c) {
                end -= c.len_utf8();
            } else {
                break;
            }
        }
        if end >= 6 && text[..end].ends_with("[DONE]") {
            end -= 6;
            // the group's leading \s* is consumed by the next iteration's trim
            continue;
        }
        break;
    }
    text[..end].to_string()
}

fn is_hex_ci(c: char) -> bool {
    c.is_ascii_hexdigit()
}

/// `(?m)^\s*(?:(?:@[\w.-]+\s+)*\[(?:MELD e:\d+|STANDING)\]\s+)?(?:MELD\s+SUBMIT\s+[0-9a-fA-F]{40,64}\s+)?(AGREED|SPLIT|RESEARCH)\s+(tip)\b`
/// as a search over `_DONE_TAIL`-stripped text. Returns (word, tip-string).
fn plain_outcome(text: &str) -> Option<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    // `^` positions under re.M: 0 and after each '\n'.
    let mut i = 0usize;
    loop {
        if let Some((w, tip)) = plain_at(&chars, i, n) {
            return Some((w, tip));
        }
        i += chars[i..].iter().position(|&c| c == '\n')? + 1;
        if i > n {
            return None;
        }
    }
}

fn skip_ws(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && is_py_space(chars[i]) {
        i += 1;
    }
    i
}

fn skip_ws1(chars: &[char], i: usize) -> Option<usize> {
    (i < chars.len() && is_py_space(chars[i])).then(|| skip_ws(chars, i + 1))
}

fn match_lit(chars: &[char], i: usize, lit: &str) -> Option<usize> {
    let end = i + lit.len();
    (end <= chars.len() && lit.bytes().enumerate().all(|(k, b)| chars[i + k] == b as char)).then_some(end)
}

/// One attempted match whose `^` anchor sits at char index `s`.
fn plain_at(chars: &[char], s: usize, n: usize) -> Option<(String, String)> {
    let mut i = skip_ws(chars, s);
    // (?:@[\w.-]+\s+)*
    while i < n && chars[i] == '@' {
        let mut j = i + 1;
        while j < n && (is_word_c(chars[j]) || matches!(chars[j], '.' | '-')) {
            j += 1;
        }
        if j == i + 1 {
            break;
        }
        let Some(next) = skip_ws1(chars, j) else { break };
        i = next;
    }
    // \[(?:MELD e:\d+|STANDING)\]\s+  (optional as a whole)
    if let Some(mut j) = match_lit(chars, i, "[MELD e:") {
        let ds = j;
        while j < n && chars[j].is_ascii_digit() {
            j += 1;
        }
        if j > ds && j < n && chars[j] == ']' {
            if let Some(next) = skip_ws1(chars, j + 1) {
                i = next;
            }
        }
    } else if let Some(next) = match_lit(chars, i, "[STANDING]").and_then(|j| skip_ws1(chars, j)) {
        i = next;
    }
    // (?:MELD\s+SUBMIT\s+[0-9a-fA-F]{40,64}\s+)?
    if let Some(j) = match_lit(chars, i, "MELD")
        .and_then(|j| skip_ws1(chars, j))
        .and_then(|j| match_lit(chars, j, "SUBMIT"))
        .and_then(|j| skip_ws1(chars, j))
    {
        let mut k = j;
        while k < n && is_hex_ci(chars[k]) {
            k += 1;
        }
        // {40,64} then \s+: a longer run fails every length the same way the regex backtracks.
        if (40..=64).contains(&(k - j)) {
            if let Some(next) = skip_ws1(chars, k) {
                i = next;
            }
        }
    }
    // (AGREED|SPLIT|RESEARCH)\s+(tip)\b
    for word in OUTCOME_WORDS {
        if let Some(tip) = match_lit(chars, i, word)
            .and_then(|j| skip_ws1(chars, j))
            .and_then(|j| plain_tip_at(chars, j, n))
        {
            return Some((word.to_string(), tip));
        }
    }
    None
}

/// `\b` at char index idx.
fn word_boundary(chars: &[char], idx: usize) -> bool {
    let left = idx > 0 && is_word_c(chars[idx - 1]);
    let right = idx < chars.len() && is_word_c(chars[idx]);
    left != right
}

/// The TIP alternatives at char index j — `[0-9a-fA-F]{40}` then
/// `[0-9a-fA-F]{64}` then `design` then `project/N`, each closed by `\b`.
fn plain_tip_at(chars: &[char], j: usize, n: usize) -> Option<String> {
    let mut hlen = 0usize;
    while j + hlen < n && is_hex_ci(chars[j + hlen]) {
        hlen += 1;
    }
    for want in [40usize, 64] {
        if hlen >= want && word_boundary(chars, j + want) {
            return Some(chars[j..j + want].iter().collect());
        }
    }
    if match_lit(chars, j, "design").is_some_and(|e| word_boundary(chars, e)) {
        return Some("design".to_string());
    }
    // project/N: [a-z0-9][a-z0-9._-]{0,63}/[1-9][0-9]* then \b
    if j < n && (chars[j].is_ascii_lowercase() || chars[j].is_ascii_digit()) {
        let mut k = j + 1;
        while k < n && chars[k].is_ascii() && is_proj_body(chars[k] as u8) {
            k += 1;
        }
        if k < n && chars[k] == '/' && k - j <= 64 {
            let mut m = k + 1;
            if m < n && chars[m] != '0' && chars[m].is_ascii_digit() {
                while m < n && chars[m].is_ascii_digit() {
                    m += 1;
                }
                if word_boundary(chars, m) {
                    return Some(chars[j..m].iter().collect());
                }
            }
        }
    }
    None
}

/// `falsifier_set(value)` — the normalized `;` items minus the placeholders,
/// sorted for determinism (callers use membership/emptiness only).
pub fn falsifier_set(value: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = value
        .unwrap_or("")
        .split(';')
        .map(|x| joined(x).to_lowercase())
        .filter(|x| !x.is_empty() && !NO_FALSIFIER.contains(&x.as_str()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `_finding_pairs(value)` -> ({id: disposition}, first-dup id or None).
pub fn finding_pairs(value: &str) -> (BTreeMap<String, String>, Option<String>) {
    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    let mut dup: Option<String> = None;
    for item in value.split(';') {
        let (key_raw, sep, disp) = partition(item, '=');
        let key = joined(key_raw).to_lowercase();
        if key.is_empty() || (sep.is_empty() && NO_FINDING.contains(&key.as_str())) {
            continue;
        }
        if pairs.contains_key(&key) && dup.is_none() {
            dup = Some(key.clone());
        }
        pairs.insert(key, joined(disp).to_lowercase());
    }
    (pairs, dup)
}

/// `str.partition(sep)`: (before, sep-or-empty, after-or-rest).
fn partition(s: &str, on: char) -> (&str, &str, &str) {
    match s.find(on) {
        Some(i) => (&s[..i], &s[i..i + on.len_utf8()], &s[i + on.len_utf8()..]),
        None => (s, "", ""),
    }
}

/// `_finding_error(value)` — the first malformed `id=disposition` item.
fn finding_error(value: &str) -> Option<String> {
    for item in value.split(';') {
        let (key_raw, sep, disposition) = partition(item, '=');
        let key = joined(key_raw);
        let disposition = joined(disposition).to_lowercase();
        if sep.is_empty() && (key.is_empty() || NO_FINDING.contains(&key.to_lowercase().as_str())) {
            continue;
        }
        if key.is_empty() {
            return Some("contains an empty finding id".to_string());
        }
        if sep.is_empty() {
            let cut: String = key.chars().take(40).collect();
            return Some(format!(
                "item {} lacks '=' (a round with no open finding writes FINDINGS: none)",
                py_repr(&cut)
            ));
        }
        if !FINDING_DISPOSITIONS.contains(&disposition.as_str()) && !is_project_row(&disposition) {
            let kcut: String = key.chars().take(40).collect();
            let dcut: String = disposition.chars().take(40).collect();
            return Some(format!(
                "item {} has disposition {}, not one of {} or project/N",
                py_repr(&kcut),
                py_repr(&dcut),
                FINDING_DISPOSITIONS.join("|")
            ));
        }
    }
    None
}

fn outcome_fix(why: &str) -> String {
    format!("{} — the block is one line: {}", why, OUTCOME_LINE)
}

const HEADER: &str = "MELD OUTCOME:";

/// Match the ASCII protocol header in the original text so offsets stay valid in UTF-8.
pub(super) fn outcome_headers(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.as_bytes()
        .windows(HEADER.len())
        .enumerate()
        .filter_map(|(at, bytes)| bytes.eq_ignore_ascii_case(HEADER.as_bytes()).then_some(at))
}

/// `parse_outcome(text)` -> (Some(outcome), None) or (None, Some(why)).
pub fn parse_outcome(text: &str) -> (Option<Outcome>, Option<String>) {
    let mut headers = outcome_headers(text);
    let Some(at) = headers.next() else {
        let stripped = strip_done_tail(text);
        if let Some((word, tip_raw)) = plain_outcome(&stripped) {
            if let Some(tip) = outcome_tip(Some(&tip_raw)) {
                let mut out = Outcome::new();
                out.insert("outcome".into(), word);
                out.insert("tip".into(), tip);
                out.insert("bar".into(), String::new());
                out.insert("findings".into(), "none".into());
                out.insert("next".into(), String::new());
                return (Some(out), None);
            }
        }
        return (None, Some(NO_BLOCK.to_string()));
    };
    if headers.next().is_some() {
        return (None, Some(format!("two {} blocks in one chunk", OUTCOME_HEAD)));
    }
    let body = strip_done_tail(&text[at + HEADER.len()..]);
    let mut parts: Vec<String> = body
        .split(['|', '\n'])
        .map(|p| py_trim(p).to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let first_words = parts.first().map(|p| py_split(p)).unwrap_or_default();
    let word = first_words
        .first()
        .map(|w| w.to_uppercase())
        .unwrap_or_default();
    if !OUTCOME_WORDS.contains(&word.as_str()) {
        return (
            None,
            Some(format!("outcome word is not one of {}", OUTCOME_WORDS.join("|"))),
        );
    }
    let mut out = Outcome::new();
    out.insert("outcome".into(), word.clone());
    let mut seen: Vec<String> = Vec::new();
    if !parts.is_empty() {
        parts.remove(0);
    }
    for part in &parts {
        let (key_raw, sep, value) = partition(part, ':');
        let key = py_trim(key_raw).to_uppercase();
        if sep.is_empty() || !OUTCOME_FIELDS.contains(&key.as_str()) {
            continue;
        }
        if seen.contains(&key) {
            return (None, Some(format!("{} block names {} twice", OUTCOME_HEAD, key)));
        }
        seen.push(key.clone());
        if !py_trim(value).is_empty() {
            out.insert(key.to_lowercase(), py_trim(value).to_string());
        }
    }
    let missing: Vec<String> = BAR_FIELDS
        .iter()
        .filter(|k| !out.contains_key(&k.to_lowercase()))
        .map(|k| k.to_string())
        .collect();
    if !missing.is_empty() {
        let mut missing = missing;
        if falsifier_set(outcome_get(&out, "falsifiers")).is_empty() && word == "AGREED" {
            let at_idx = if missing[0] == "BAR" { 0 } else { 1 };
            missing.insert(at_idx, "FALSIFIERS".to_string());
        }
        return (
            None,
            Some(outcome_fix(&format!(
                "{} block lacks {}",
                OUTCOME_HEAD,
                missing.join(", ")
            ))),
        );
    }
    let findings = outcome_get(&out, "findings").unwrap_or("");
    if let Some(bad) = finding_error(findings) {
        return (None, Some(outcome_fix(&format!("FINDINGS {}", bad))));
    }
    let (_pairs, dup) = finding_pairs(findings);
    if let Some(dup) = dup {
        let cut: String = dup.chars().take(40).collect();
        return (
            None,
            Some(format!(
                "FINDINGS names finding {} twice",
                crate::render::launder(&cut)
            )),
        );
    }
    let tip_raw = outcome_get(&out, "tip").unwrap_or("");
    let Some(tip) = outcome_tip(Some(tip_raw)) else {
        return (
            None,
            Some("TIP is not one full commit id, design, or project/N".to_string()),
        );
    };
    out.insert("tip".into(), tip);
    if word == "AGREED" && falsifier_set(outcome_get(&out, "falsifiers")).is_empty() {
        return (
            None,
            Some(outcome_fix(
                "AGREED names no FALSIFIERS: a meld that agrees the shape and leaves the falsifier set open has not converged; name the closed set of classes the next read may bind",
            )),
        );
    }
    (Some(out), None)
}

/// `reported_outcome(text)`: the row projection — a malformed block is data
/// with an INVALID outcome, not an absent block.
pub fn reported_outcome(text: &str) -> Option<Outcome> {
    let (parsed, why) = parse_outcome(text);
    match (parsed, why) {
        (None, Some(w)) if w != NO_BLOCK => {
            let mut out = Outcome::new();
            out.insert("outcome".into(), "INVALID".into());
            out.insert("why".into(), w);
            out.insert("tip".into(), String::new()); // Python None; "" reads falsy the same way here
            Some(out)
        }
        (p, _) => p,
    }
}

/// `meldblock._normal(field, value)` — one comparable spelling.
/// FINDINGS is the sorted `id=disp` pair list; every other field the
/// whitespace-normalized casefolded text. The tuple's exact repr never leaves
/// this module — comparisons only need equality, so a canonical join serves.
pub fn normal(field: &str, value: Option<&str>) -> String {
    if field == "findings" {
        let (pairs, _dup) = finding_pairs(value.unwrap_or(""));
        return pairs
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("\u{1}");
    }
    joined(value.unwrap_or("")).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::outcome_headers;

    #[test]
    fn headers_preserve_original_utf8_offsets_and_spelling() {
        let text = "Résumé\nMeld Outcome: first\nmeld outcome: second";
        let matched: Vec<_> = outcome_headers(text)
            .map(|at| text[at..].lines().next().unwrap())
            .collect();
        assert_eq!(matched, ["Meld Outcome: first", "meld outcome: second"]);
    }
}
