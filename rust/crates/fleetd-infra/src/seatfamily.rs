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

/// Owner-controlled list of registered families that may accept other people’s work.
pub const SHARED_FAMILIES: &str = "seat.shared_families";

/// The words that count: his list, or his `{add, drop}` over the shipped one, else the shipped one. A delta read as it
/// stands is no list, and shares nothing.
pub fn shared_words(own: Option<&Value>) -> Value {
    let shipped = crate::settings_read::fleet_default(SHARED_FAMILIES);
    let over = own.and_then(|own| crate::settings_keyed::resolve_delta(&crate::settings_read::as_words_val(&shipped), own));
    over.map(Into::into).or_else(|| own.cloned()).unwrap_or(shipped)
}

/// Why an agent does not take somebody's question, and the one place where its owner changes that. True whether a person's plan
/// pays for it or a server of the owner's own that he has not opened: which of them is not known here, so both are said.
pub const ONLY_ITS_OWNER: &str = "takes work only from its owner, because it may run on a personal plan or Fleet does not know its model; its owner can open it in Fleet's settings, under seat.shared_families";

/// Only a registered billing family can share work. Validate the entire list, even after a match.
pub fn serves_others(seat: &str, record: &Map<String, Value>, words: &Value) -> bool {
    let (Some(family), Some(words)) = (registered_family(seat, record), words.as_array()) else { return false };
    let mut shared = false;
    for word in words {
        let Some(word) = word.as_str() else { return false };
        if let Some(prefix) = word.strip_suffix("-*") {
            if !family_word(prefix) { return false; }
            shared |= family.strip_prefix(prefix).and_then(|tail| tail.strip_prefix('-')).is_some_and(|suffix| !suffix.is_empty());
        } else {
            if !family_word(word) || word == UNKNOWN_WORD { return false; }
            shared |= family == word;
        }
    }
    shared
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
/// `gemini`, `openai-api-astra` beside `codex` and `demomb` beside `deepseek`.
pub fn same_eyes(one: &str, two: &str) -> bool {
    let eyes = |word: &str| {
        let word = word.trim().to_ascii_lowercase();
        // `VENDOR-...` is who bills the seat, and the vendor's eyes.
        match word.split_once('-').map_or(word.as_str(), |(vendor, _)| vendor) {
            "anthropic" => "claude".to_owned(),
            "gemini" => "gemini".to_owned(),
            "openai" => "codex".to_owned(),
            "demomb" => "deepseek".to_owned(),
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

/// Shipped default for `vendorread.antigravity_model_groups`: which Antigravity quota group each model id prefix draws.
pub const DEFAULT_ANTIGRAVITY_MODEL_GROUPS: &[&str] = &[
    "gemini=Gemini Models",
    "claude=Claude and GPT models",
    "gpt=Claude and GPT models",
];

/// The running model named on a seat record (`upstream_model`, else `model`, else `antigravity_launch.model`, else
/// `--model` in `agent_cmd`).
pub fn record_model(record: &Map<String, Value>) -> Option<String> {
    if let Some(m) = ["upstream_model", "model"]
        .iter()
        .find_map(|k| record.get(*k)?.as_str().map(str::trim).filter(|m| !m.is_empty()))
    {
        return Some(m.to_owned());
    }
    if let Some(m) = record
        .get("antigravity_launch")
        .and_then(|v| v.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        return Some(m.to_owned());
    }
    let cmd = record.get("agent_cmd").and_then(Value::as_str)?;
    let mut parts = cmd.split_whitespace();
    while let Some(tok) = parts.next() {
        let raw = if tok == "--model" {
            parts.next()
        } else {
            tok.strip_prefix("--model=")
        };
        if let Some(val) = raw {
            let trimmed = val.trim_matches(|c| c == '\'' || c == '"').trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// The Antigravity quota group (`"gemini models"`, `"claude and gpt models"`) a seat draws, from explicit
/// `antigravity_group` or derived from the running model ([`record_model`]) via `model_groups`
/// (`vendorread.antigravity_model_groups` `PREFIX=GROUP` pairs, longest prefix first; falls back to
/// [`DEFAULT_ANTIGRAVITY_MODEL_GROUPS`] when empty).
pub fn antigravity_model_group(record: &Map<String, Value>, model_groups: &[String]) -> Option<String> {
    if let Some(g) = record
        .get("antigravity_group")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|g| !g.is_empty())
    {
        return Some(g.to_lowercase());
    }
    let model = record_model(record)?;
    let lower = model.trim().to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(&lower).trim();
    if tail.is_empty() {
        return None;
    }
    let defaults: Vec<String>;
    let words: &[String] = if model_groups.is_empty() {
        defaults = DEFAULT_ANTIGRAVITY_MODEL_GROUPS.iter().map(|s| (*s).to_owned()).collect();
        &defaults
    } else {
        model_groups
    };
    let mut best: Option<(usize, String)> = None;
    for word in words {
        let Some((prefix, group)) = word.split_once('=') else { continue };
        let prefix = prefix.trim().to_ascii_lowercase();
        let group = group.trim().to_lowercase();
        if !prefix.is_empty() && !group.is_empty() && tail.starts_with(&prefix) && best.as_ref().is_none_or(|(n, _)| prefix.len() > *n) {
            best = Some((prefix.len(), group));
        }
    }
    best.map(|(_, g)| g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sharing_is_by_registered_family_and_a_complete_list() {
        let shipped = crate::settings_read::fleet_default(SHARED_FAMILIES);
        let allows = |family: Value, words: &Value| serves_others("agent", json!({"family": family, "model": "claude"}).as_object().unwrap(), words);
        for family in ["anthropic-api-opus", "openai-api-astra"] { assert!(allows(json!(family), &shipped)); }
        for family in ["openai-api-", "openai-apix", "claude", "qwen4", "unknown"] { assert!(!allows(json!(family), &shipped)); }
        assert!(!serves_others("agent", &Map::new(), &shipped));
        assert!(allows(json!("qwen4"), &json!(["qwen4"])));
        for words in [Value::Null, json!("qwen4"), json!([]), json!(["qwen4", 42]), json!(["qwen4", "*"])] {
            assert!(!allows(json!("qwen4"), &words));
        }
    }

    #[test]
    fn antigravity_model_group_maps_claude_and_gemini_models_from_record_or_cmd() {
        let opus = json!({"model": "claude-opus-5-5-medium"}).as_object().unwrap().clone();
        assert_eq!(antigravity_model_group(&opus, &[]).as_deref(), Some("claude and gpt models"));

        let neon = json!({"model": "gemini-4-neon-high"}).as_object().unwrap().clone();
        assert_eq!(antigravity_model_group(&neon, &[]).as_deref(), Some("gemini models"));

        let cmd_only = json!({"agent_cmd": "/home/op/.local/bin/agy --model claude-sonnet-5-5-high"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(antigravity_model_group(&cmd_only, &[]).as_deref(), Some("claude and gpt models"));

        let explicit = json!({"antigravity_group": "Gemini Models", "model": "claude-opus-5-5-medium"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(antigravity_model_group(&explicit, &[]).as_deref(), Some("gemini models"));

        let unknown = json!({"model": "unclassified-x"}).as_object().unwrap().clone();
        assert_eq!(antigravity_model_group(&unknown, &[]), None);
    }
}
