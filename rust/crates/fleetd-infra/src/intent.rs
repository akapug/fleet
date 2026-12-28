//! A row states its stage in `intent`, one of [`INTENTS`]: `probe` = local, cheap, never ships (the land door refuses
//! its tips on a release or export path, fleetd-gates `land::never_ship`); `scale` = meant to ship, and it
//! replaces the probe. A row that states none says nothing, so nothing filed before the cycle is retroactively
//! labelled and no reader is ever blocked by a word it was never told.
//!
//! THIS IS THE ONE COPY, and it lives here, in the crate every other one already links. The task record's list and
//! show head (fleetd-tasks verbs), the helper pool's brief (fleetd-tasks resident), the console's board, decisions
//! and /work (duty 12), the lead's run-next row (duty 10) and the held/free rows (fleetd-bones) all read it from
//! here, because each of them once kept its own copy of the words and the copies could disagree. The project's
//! declared stage for a row that states none is `tasks.work_default`, read by each surface from the settings it
//! already holds.

use serde_json::{Map, Value};

/// The words a row's `intent` takes. `probe` = local, never ships: the land door refuses its tips on a release or
/// export path. `scale` = meant to ship. `fab task add --intent` and `fab task update --intent` read this same set
/// through [`read`], so a word a row may state is a word every reader knows.
pub const INTENTS: [&str; 2] = ["probe", "scale"];

/// The ranks a task row may carry, highest first. Every row, door and list was written against these four.
pub const PRIORITIES: [&str; 4] = ["P0", "P1", "P2", "P3"];

/// The old spelling of [`INTENTS`][0], read as the stage it became. ONE LIST, HERE, in the one copy: a row, a flag
/// or a declared stage that says `work` says `probe`, and nothing else on disk is rewritten to say so.
const READS_AS: [(&str, &str); 1] = [("work", "probe")];

/// The one reading of a stage word: a word of [`INTENTS`], or the old spelling read as the stage it became.
/// Anything else is NONE, so a reader never guesses a stage no word names. Every surface that takes a word from a
/// row, a flag or a declared stage goes through here, which is why an old row still reads.
pub fn read(word: &str) -> Option<&'static str> {
    INTENTS
        .iter()
        .find(|w| **w == word)
        .copied()
        .or_else(|| READS_AS.iter().find(|(old, _)| *old == word).map(|(_, stage)| *stage))
}

/// The word a row's `intent` holds, read by [`read`]: one of [`INTENTS`], the old spelling read as the stage it
/// became. Anything else (absent, not a string, or a word no reader knows) is NONE: a reader never guesses a stage
/// a row did not state.
fn word(field: Option<&Value>) -> Option<&'static str> {
    field.and_then(Value::as_str).and_then(read)
}

/// The stated intent as the title's prefix: `[probe] ` or `[scale] ` for a row that states one, and for a row that
/// states none the project's declared stage (`default`, read by [`read`], so a project whose setting still holds
/// the old word shows the stage it names) when it names one. Nothing otherwise: an empty or unknown default shows
/// nothing rather than a word no catalog holds.
///
/// The prefix travels WITH the title on every surface, so a row reads the same stage in the list, the board, the
/// brief and the report; it blocks nothing.
fn prefixed(word: Option<&'static str>, default: &str) -> String {
    if let Some(w) = word {
        return format!("[{w}] ");
    }
    match read(default.trim()) {
        Some(d) => format!("[{d}] "),
        None => String::new(),
    }
}

/// The row's stated intent, when it states one of [`INTENTS`]: NONE for anything else, so a reader never guesses a
/// stage a row did not state.
pub fn stated(row: &Value) -> Option<&'static str> {
    word(row.get("intent"))
}

/// [`stated`] for a row held as a map, which is how the task record (`fleetd_infra::ledger::Row`) and the helper
/// pool's projection hold one.
pub fn stated_map(row: &Map<String, Value>) -> Option<&'static str> {
    word(row.get("intent"))
}

/// [`prefix`] for a row held as a value.
pub fn prefix(row: &Value, default: &str) -> String {
    prefixed(stated(row), default)
}

/// [`prefix`] for a row held as a map.
pub fn prefix_map(row: &Map<String, Value>, default: &str) -> String {
    prefixed(stated_map(row), default)
}

/// A title with [`prefix`]'s stage taken off it: a surface that shows the row's own words and no stage reads them
/// bare, while every surface that keeps the stage keeps [`prefix`]. A title that carries no stage word is itself.
pub fn bare(title: &str) -> &str {
    let Some(rest) = title.strip_prefix('[') else { return title };
    let Some((word, after)) = rest.split_once("] ") else { return title };
    read(word).map_or(title, |_| after)
}

/// argparse's `choices=` refusal for `--intent` (and the words `fab task add`'s own refusal names). A flag that
/// says `work` is taken and read as `probe`, so the refusal names only a word no reader knows.
pub fn refused_choice(value: &str) -> Option<String> {
    if read(value).is_some() {
        None
    } else {
        Some(format!("--intent is one of {}, got {value}", INTENTS.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// danger: refusal: a row that silently loses its probe/scale mark is a refusal-class fault — the reader cannot
    /// tell a probe (never ships) from a row meant to ship, and the land door's own refusal names the row.
    ///
    /// THE FIRST THREE LINES ARE THE OLD WORD'S EVIDENCE: a row, a declared stage and a flag that still say `work`
    /// read as `probe`, so nothing filed before the rename stops reading. They stay, and they are not rewritten.
    #[test]
    fn the_prefix_is_the_rows_own_word_and_the_default_only_when_it_states_none() {
        assert_eq!(prefix(&json!({"intent": "work"}), "scale"), "[probe] ", "the old word reads as probe");
        assert_eq!(prefix(&json!({}), "work"), "[probe] ", "a declared stage that still holds the old word reads as probe");
        assert_eq!(refused_choice("work"), None, "a flag that still says the old word is taken");
        assert_eq!(prefix(&json!({"intent": "probe"}), "scale"), "[probe] ");
        assert_eq!(prefix(&json!({"intent": "scale"}), "work"), "[scale] ");
        assert_eq!(prefix(&json!({}), "probe"), "[probe] ", "a row that states none shows the project's stage");
        assert_eq!(prefix(&json!({"intent": "wrok"}), "probe"), "[probe] ", "a word no reader knows is not a stage, so the declared stage shows");
        assert_eq!(stated(&json!({"intent": "work"})), Some("probe"));
        assert_eq!(stated(&json!({"intent": "probe"})), Some("probe"));
        assert_eq!(stated(&json!({"intent": "scale"})), Some("scale"));
        assert_eq!(stated(&json!({"intent": "wrok"})), None);
        assert_eq!(stated(&json!({})), None);
        assert_eq!(prefix(&json!({}), ""), "", "an empty default names no stage");
        assert_eq!(prefix(&json!({}), "wrok"), "", "an unknown default names no stage");
        assert!(refused_choice("wrok").unwrap().contains("--intent is one of probe, scale"));
    }

    /// danger: refusal: the record holds a row as a MAP, the projection and the console hold it as a VALUE; a reader
    /// that reads the wrong shape silently shows no stage, and a probe then reads as a row meant to ship.
    #[test]
    fn a_row_held_as_a_map_says_the_same_stage_as_the_same_row_held_as_a_value() {
        let row = json!({"intent": "scale", "title": "t"});
        let map = row.as_object().cloned().expect("a json object is a map");
        assert_eq!(prefix_map(&map, "work"), prefix(&row, "work"));
        assert_eq!(stated_map(&map), stated(&row));
        // A map with no intent shows the declared stage, as a value does.
        let bare = serde_json::Map::new();
        assert_eq!(prefix_map(&bare, "scale"), prefix(&json!({}), "scale"));
        assert_eq!(prefix_map(&bare, ""), prefix(&json!({}), ""), "an unknown shape names no stage either");
    }
}
