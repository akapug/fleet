//! Which model family a seat record names. One reader for the seat register, the chat and the landing door, which asks
//! whether two families saw a change.

use serde_json::{Map, Value};

/// What a page says of a seat whose record names no family.
pub const UNKNOWN_WORD: &str = "unknown";

pub fn family_word(word: &str) -> bool {
    let b = word.as_bytes();
    !b.is_empty() && b.len() <= 32 && b[0].is_ascii_lowercase() && b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}

/// Seat identity comes from the register, not a program, provider, model or a slice of the seat name.
pub fn registered_family<'a>(seat: &str, record: &'a Map<String, Value>) -> Option<&'a str> {
    let family = record.get("family")?.as_str()?;
    names_a_family(seat, family).then_some(family)
}

/// The family whose eyes a seat reads with, for a cross-family read: `claude` when the register names a Claude model as the one that answers (`upstream_model`, else `model`), whatever program or key serves it, else its [`registered_family`].
pub fn reading_family<'a>(seat: &str, record: &'a Map<String, Value>) -> Option<&'a str> {
    let model = ["upstream_model", "model"].iter().find_map(|k| record.get(*k)?.as_str().map(str::trim).filter(|m| !m.is_empty()));
    if model.is_some_and(|m| m.to_ascii_lowercase().rsplit('/').next().is_some_and(|m| m.starts_with("claude"))) {
        return Some("claude");
    }
    registered_family(seat, record)
}

/// Whether two family words name the same models' eyes, so that a read under one is no other family's read of a change
/// under the other. The register and the log hold `anthropic` and `anthropic-api-opus` beside `claude`, `gemini-agy` beside
/// `gemini`, `openai-api-astra` beside `codex` and `demokb` beside `deepseek`.
pub fn same_eyes(one: &str, two: &str) -> bool {
    let eyes = |word: &str| {
        let word = word.trim().to_ascii_lowercase();
        // `VENDOR-...` is who bills the seat, and the vendor's eyes.
        match word.split_once('-').map_or(word.as_str(), |(vendor, _)| vendor) {
            "anthropic" => "claude".to_owned(),
            "gemini" => "gemini".to_owned(),
            "openai" => "codex".to_owned(),
            "demokb" => "deepseek".to_owned(),
            _ => word,
        }
    };
    eyes(one) == eyes(two)
}

/// A word that names a family for `seat`: a family word, not `unknown`, and not the seat's own name. The one rule
/// [`registered_family`] reads a record by and `fleet seat add --family` admits a word by.
pub fn names_a_family(seat: &str, family: &str) -> bool {
    family_word(family) && family != UNKNOWN_WORD && !family.eq_ignore_ascii_case(seat)
}
