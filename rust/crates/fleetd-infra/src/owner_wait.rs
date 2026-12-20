//! Whose move a task row waits on: the owner's, or an agent's. One copy for the On You page (fleetd-console) and the
//! pager that tells the project lead a row waiting on the owner went late (fleetd-bones `ownerwait`).
//!
//! The task record already carries the words: a row parked on the owner's decision says so in its `next`, its `note`
//! or the `because` of its last `clock_move`. A row waits on the owner when any of those says one of the phrases
//! (`console.owner_wait_phrases`, `{owner}` standing for the owner's name), compared casefolded. No new field is added.

use serde_json::Value;

/// The default of `console.owner_wait_phrases`: the words a row's own text uses when the owner must act.
pub const DEFAULT_PHRASES: &[&str] = &[
    "waits on {owner}",
    "waiting on {owner}",
    "until {owner}",
    "{owner} decides",
    "{owner} to decide",
    "owner decision",
];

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

/// A missing owner name disables name phrases only; an empty phrase list disables all matches.
pub fn waits_on_owner(row: &Value, owner: &str, phrases: &[String]) -> bool {
    let owner = owner.trim().to_lowercase();
    let texts = words_of(row).map(str::to_lowercase);
    phrases.iter().any(|p| {
        let p = p.trim().to_lowercase();
        if p.is_empty() || (p.contains("{owner}") && owner.is_empty()) { return false; }
        let p = p.replace("{owner}", &owner);
        texts.iter().any(|t| affirmative(t, &p))
    })
}

/// The owner's name as the settings give it: the first of `chat.owner_names`, else the login, else "owner".
pub fn owner_name(values: &serde_json::Map<String, Value>) -> String {
    values.get("chat.owner_names").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .map(str::trim).find(|s| !s.is_empty()).map(str::to_owned)
        .or_else(|| ["LOGNAME", "USER"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())))
        .unwrap_or_else(|| "owner".to_owned())
}

/// When the row became one of the owner's asks: the instant its `label` was added, else when it was created. None when
/// the row records neither.
pub fn asked_at(row: &Value, label: &str) -> Option<f64> {
    let added = row.pointer("/label_update/added").and_then(Value::as_array)
        .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|l| l == label));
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
    }
}
