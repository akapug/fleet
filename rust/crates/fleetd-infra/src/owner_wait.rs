//! Whose move a task row waits on: the owner's, or an agent's. One copy for the On You page (fleetd-console) and the
//! pager that tells the project lead a row waiting on the owner went late (fleetd-bones `ownerwait`).
//!
//! The task record already carries the words: a row parked on the owner's decision says so in its `next`, its `note`
//! or the `because` of its last `clock_move`. A row waits on the owner when any of those says one of the phrases
//! (`console.owner_wait_phrases`, `{owner}` standing for the owner's name), compared casefolded. No new field is added.

use crate::regex::{python, Regex};
use serde_json::Value;

/// The one-word label marking a row whose next step waits on the owner (`fab task update ID --add-label waits:owner`).
const WAIT_LABEL: &str = "waits:owner";

/// The default of `console.owner_wait_phrases`: the words a row's own text uses when the owner must act.
pub const DEFAULT_PHRASES: &[&str] = &[
    "waits on {owner}",
    "waiting on {owner}",
    "until {owner}",
    "{owner} decides",
    "{owner} to decide",
    "owner decision",
];

/// Whether `word` is an explicit owner-wait marker (`waits:owner`, `owner-only`, `needs-person`).
pub fn is_wait_marker(word: &str) -> bool {
    let low = word.trim().to_ascii_lowercase();
    if low == WAIT_LABEL || matches!(low.as_str(), "owner-only" | "needs-person") {
        return true;
    }
    low.split_once(':')
        .is_some_and(|(k, v)| k.trim() == "waits" && v.trim() == "owner")
}

/// Whether `row` explicitly marks that its next step waits on the owner: a `waits:owner` (or `owner-only` /
/// `needs-person`) label or ref, or top-level `"waits": "owner"`.
pub fn marked_waits_on_owner(row: &Value) -> bool {
    let has_word = |field: &str| {
        row.get(field)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(is_wait_marker))
    };
    has_word("labels")
        || has_word("refs")
        || row
            .get("waits")
            .and_then(Value::as_str)
            .is_some_and(|w| w.trim().eq_ignore_ascii_case("owner"))
}

/// The text a row's wait is said in: its next step, its note, and why its clock last moved.
fn words_of(row: &Value) -> [&str; 3] {
    ["/next", "/note", "/clock_move/because"].map(|p| row.pointer(p).and_then(Value::as_str).unwrap_or(""))
}

// Match names as words, not prefixes of another person's name. Reject direct negations
// of this occurrence only: a later clause can still name a real wait.
fn affirmative(text: &str, phrase: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(phrase).any(|(i, hit)| {
        let before = &text[..i];
        let after = &text[i + hit.len()..];
        if (hit.starts_with(word) && before.ends_with(word)) || (hit.ends_with(word) && after.starts_with(word)) {
            return false;
        }
        let mut prior = before.split_whitespace().rev();
        match prior.next() {
            Some("no" | "not" | "never" | "without") => false,
            Some("longer") if prior.next() == Some("no") => false,
            _ => true,
        }
    })
}

/// A missing owner name disables name phrases only; an empty phrase list disables phrase matches.
/// An explicit owner-wait marker (`waits:owner` label/ref, `owner-only`, `needs-person`, or `waits: "owner"`) always holds.
pub fn waits_on_owner(row: &Value, owner: &str, phrases: &[String]) -> bool {
    if marked_waits_on_owner(row) {
        return true;
    }
    let owner = owner.trim().to_lowercase();
    let texts = words_of(row).map(str::to_lowercase);
    phrases.iter().any(|p| {
        let p = p.trim().to_lowercase();
        if p.is_empty() || (p.contains("{owner}") && owner.is_empty()) { return false; }
        let p = p.replace("{owner}", &owner);
        texts.iter().any(|t| affirmative(t, &p))
    })
}

/// How far before a question a word that turns it ("no question for him") is looked for, in characters.
const TURNED_WITHIN: usize = 60;

/// The sentence of `text` that hands the owner a question, or None. `patterns` (`asked_before.question_patterns`) are read
/// case-blind with `{owner}` standing for any of `owners` or "the owner". What stands in double quotes is somebody's words and hands
/// over nothing, and a sentence that says there is none ("no", "not", "answered" shortly before, in the same clause) neither.
pub fn hands_a_question(text: &str, owners: &[String], patterns: &[String]) -> Option<String> {
    let low = crate::ownerwords::fold(text).to_lowercase();
    if !names_of(owners).iter().any(|n| low.contains(n.as_str())) && !low.contains("owner decision") {
        return None;
    }
    question_in(text, owners, patterns)
}

fn names_of(owners: &[String]) -> Vec<String> {
    owners.iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).chain(["the owner".into()]).collect()
}

/// [`hands_a_question`] of a text that is his to read, so it need not name him.
pub fn question_in(text: &str, owners: &[String], patterns: &[String]) -> Option<String> {
    let flat = crate::ownerwords::fold(text);
    let names = names_of(owners);
    let any = names.iter().map(|n| escaped(n)).collect::<Vec<_>>().join("|");
    let asks: Vec<Regex> = patterns.iter().filter(|p| !p.trim().is_empty())
        .filter_map(|p| python(&format!("(?i){}", p.replace("{owner}", &format!("(?:{any})")))).ok()).collect();
    let turned = python(r"(?i)\b(?:no|not|nothing|never|none|without|instead of|answered|closed|settled|don't)\b").ok()?;
    let mut said = String::new();
    for (n, part) in flat.split('"').enumerate() {
        said.push_str(if n % 2 == 0 { part } else { "\"\"" });
    }
    let stop = python(r"[.!?;]\s").ok()?;
    let ends = stop.find_iter(&said).map(|m| m.end()).chain([said.len()]);
    let mut from = 0;
    for end in ends {
        let sentence = said[from..end].trim();
        from = end;
        let hit = asks.iter().flat_map(|rx| rx.find_iter(sentence)).any(|m| {
            let before = &sentence[..m.start()];
            let clause = before.rsplit(['.', ';', ':', '!', '?']).next().unwrap_or("");
            !turned.find_iter(clause).any(|t| clause[t.end()..].chars().count() <= TURNED_WITHIN)
        });
        if hit {
            return Some(sentence.to_owned());
        }
    }
    None
}

fn escaped(name: &str) -> String {
    name.chars().flat_map(|c| (!c.is_alphanumeric() && c != ' ').then_some('\\').into_iter().chain([c])).collect()
}

/// The owner's name as the settings give it: the first of `chat.owner_names`, else the login, else "owner".
pub fn owner_name(values: &serde_json::Map<String, Value>) -> String {
    values.get("chat.owner_names").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .map(str::trim).find(|s| !s.is_empty()).map(str::to_owned)
        .or_else(|| ["LOGNAME", "USER"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())))
        .unwrap_or_else(|| "owner".to_owned())
}

/// When the row became one of the owner's asks (or marked `waits:owner`): the instant its `label` or wait marker was
/// added, else when it was created. None when the row records neither.
pub fn asked_at(row: &Value, label: &str) -> Option<f64> {
    let added = row.pointer("/label_update/added").and_then(Value::as_array)
        .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|l| (!label.is_empty() && l == label) || is_wait_marker(l)));
    let from = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0);
    added.then(|| from(row.pointer("/label_update/at"))).flatten().or_else(|| from(row.get("created")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn phrases() -> Vec<String> { DEFAULT_PHRASES.iter().map(|s| (*s).to_owned()).collect() }

    #[test]
    fn a_row_waits_on_the_owner_when_its_own_words_say_so() {
        let by_because = json!({"next": "film made", "clock_move": {"because": "waits on Quinn watching the film"}});
        let by_note = json!({"note": "parked until quinn decides"});
        let agent = json!({"next": "seat is running the bench", "note": "waits on the build"});
        assert!(waits_on_owner(&by_because, "quinn", &phrases()));
        assert!(waits_on_owner(&by_note, "Quinn", &phrases()));
        assert!(!waits_on_owner(&agent, "quinn", &phrases()));
        assert!(!waits_on_owner(&by_because, "", &phrases()), "no owner name, no name phrase");
        assert!(!waits_on_owner(&by_because, "quinn", &[]), "no phrases say nothing");
    }

    #[test]
    fn owner_wait_needs_a_whole_affirmative_phrase() {
        let waits = |note: &str| waits_on_owner(&json!({"note": note}), "Quinn", &phrases());
        for note in ["until Quinnell responds", "McQuinn decides", "no owner decision needed",
                     "not waiting on Quinn", "no longer waiting on Quinn", "owner decisions logged"] {
            assert!(!waits(note), "false owner page: {note}");
        }
        assert!(waits("Not waiting on Quinnell; waiting on QUINN."));
        assert!(waits("No build left. Owner decision: which date?"));
        assert!(waits("Not waiting on Quinn for A; waiting on Quinn for B."));
    }

    #[test]
    fn a_row_is_asked_when_its_label_was_added_else_created() {
        let row = json!({"created": 100.0, "label_update": {"added": ["owner-ask"], "at": 200.0}});
        assert_eq!(asked_at(&row, "owner-ask"), Some(200.0));
        assert_eq!(asked_at(&row, "other"), Some(100.0));
        assert_eq!(asked_at(&json!({}), "owner-ask"), None);
        let wait_row = json!({"created": 100.0, "labels": ["waits:owner"], "label_update": {"added": ["waits:owner"], "at": 250.0}});
        assert_eq!(asked_at(&wait_row, "owner-ask"), Some(250.0));
        assert!(marked_waits_on_owner(&wait_row));
        assert!(waits_on_owner(&wait_row, "", &[]));
        assert!(marked_waits_on_owner(&json!({"waits": "owner"})));
        assert!(marked_waits_on_owner(&json!({"refs": ["waits:owner"]})));
        assert!(!marked_waits_on_owner(&json!({"labels": ["post-0.1"]})));
    }
}
