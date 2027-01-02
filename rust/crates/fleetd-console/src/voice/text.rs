//! Small helpers for words and files that several parts of the voice use.

use fleetd_chat::settings::Settings;
use std::collections::HashSet;

pub(crate) use fleetd_seats::pytext::one_line as single_line;

pub(crate) fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let kept: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{kept}…")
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

/// Every line that the filter of chat posts would refuse is left out; what it refuses only as a whole is left out whole.
pub(super) fn without_secrets(text: &str, settings: &Settings) -> String {
    let refused = |text: &str| fleetd_chat::outboundguard::check(text, "voice", Some(settings)).is_some();
    if !refused(text) {
        return text.to_owned();
    }
    let kept: Vec<&str> = text.lines().filter(|l| !refused(l)).collect();
    let kept = kept.join("\n");
    if refused(&kept) { String::new() } else { kept }
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: secret: a key that stands in what a command printed is read by the model and said to him
    #[test]
    fn a_secret_that_a_command_printed_reaches_no_model() {
        let key = format!("ANTHROPIC_AUTH_TOKEN=sk-ant-{}", "a1B2".repeat(12));
        let settings = Settings::new(&std::env::temp_dir().join("no-settings-here"));
        assert_eq!(without_secrets(&format!("box-a is up\n{key}\nbox-b sleeps"), &settings), "box-a is up\nbox-b sleeps");
        assert_eq!(without_secrets(&key, &settings), "");
    }
}
