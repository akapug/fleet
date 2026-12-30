//! Small helpers for words and files that several parts of the voice use.

use fleetd_infra::filecache::read_bounded;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

pub(crate) fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let kept: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

pub(super) fn clip_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let end = s.floor_char_boundary(max_bytes.saturating_sub(3));
    format!("{}...", &s[..end])
}

pub(super) fn is_noise_text(text: &str) -> bool {
    let s = text.trim();
    s.is_empty() || s.starts_with('[') || (s.starts_with('{') && s.ends_with('}'))
}

pub(super) fn clean_spoken(s: &str, fallback: &str) -> String {
    let line = single_line(s);
    if line.is_empty() {
        fallback.to_owned()
    } else {
        clip_chars(&line, 360)
    }
}

pub(crate) fn normalize_sentence(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn is_repeatable_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "one moment"
            | "go on im listening"
            | "go on i m listening"
            | "let me check"
            | "let me check that"
            | "checking now"
            | "asking the lead"
            | "sent"
            | "i hear you"
            | "that is already on its way"
            | "i was restarted please say that again"
    )
}

/// The sentences of `text` that this turn has not said yet: the model may write one twice over. What was said in an earlier
/// turn is said again, for an answer he asks for again is whole.
pub(crate) fn unsaid_in(said: &[String], text: &str) -> String {
    let mut seen: HashSet<String> = said.iter().flat_map(|t| split_sentences_for_dedup(t)).map(|s| normalize_sentence(&s)).collect();
    let new = |sentence: &String| {
        let norm = normalize_sentence(sentence);
        norm.len() < 12 || seen.insert(norm)
    };
    split_sentences_for_dedup(text).into_iter().filter(new).collect::<Vec<_>>().join(" ")
}

pub(crate) fn split_sentences_for_dedup(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        cur.push(c);
        if matches!(c, '.' | '?' | '!') {
            let next = chars.get(i + 1).copied();
            let prev = if i > 0 { chars.get(i - 1).copied() } else { None };
            let decimal = c == '.'
                && prev.is_some_and(|p| p.is_ascii_digit())
                && next.is_some_and(|n| n.is_ascii_digit());
            if !decimal && next.is_none_or(char::is_whitespace) {
                let t = cur.trim().to_owned();
                if !t.is_empty() {
                    out.push(t);
                }
                cur.clear();
            }
        }
    }
    let rem = cur.trim().to_owned();
    if !rem.is_empty() {
        out.push(rem);
    }
    out
}

pub(super) fn clip_words(s: &str, max_words: usize) -> String {
    s.split_whitespace().take(max_words).collect::<Vec<_>>().join(" ")
}

pub(super) fn clip_text(s: &str, max_chars: usize) -> String {
    let clean = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let head: String = clean.chars().take(max_chars).collect();
    let sentence = head.match_indices(['.', '!', '?']).rfind(|(at, _)| head[at + 1..].starts_with(' '));
    match sentence {
        Some((at, _)) => head[..=at].to_owned(),
        None => {
            let words = head.rsplit_once(' ').map_or(head.as_str(), |(words, _)| words);
            format!("{}.", words.trim_end_matches([' ', '.', ',', ':', ';', '-', '—']))
        }
    }
}

/// Maximum bytes read of one seat's or project's own file.
const META_MAX_BYTES: u64 = 64 * 1024;

pub(super) fn read_json_bounded(path: &Path) -> Option<Value> {
    let bytes = read_bounded(path, META_MAX_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}
