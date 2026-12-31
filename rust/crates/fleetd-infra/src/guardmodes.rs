//! `judge.guard_modes`: what the owner made of one guard, a JSON object of guard id to `note` or `off`. A guard it does not
//! name refuses, as it always did. The key is the id the friction ledger names the guard by: a rule (`hub-cost`), one part
//! of a rule file (`file-write/destructive-git`, rule and name), a commit, push or landing check (`edit-checks/reach`).
//!
//! Every place that composes a refusal asks the one question here, [`GuardModes::stands`], with the id and the whole
//! reason. A guard he turned down is still counted, with its mode, under a reason no reader takes for a refusal
//! (`<friction.bypass_prefix>note.<part>`): a guard without a number is one he can never judge again. A value that is
//! neither word leaves the guard on; the settings store refuses to write one and writes down once that it read one.
//! It is here, below every crate that refuses something, so they all read one setting one way.

use std::collections::BTreeMap;

use serde_json::Value;

pub const KEY: &str = "judge.guard_modes";
/// `friction.bypass_prefix` as it ships, for a caller that cannot read it.
pub const BYPASS_PREFIX: &str = "bypass:";
/// Who chose, as the note says it.
pub const OWNER_CHOICE: &str = "by the owner's choice";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The refusal is said, and the call goes on.
    Note,
    /// The refusal is dropped without a word.
    Off,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Mode::Note => "note",
            Mode::Off => "off",
        }
    }

    fn of(value: &Value) -> Option<Mode> {
        [Mode::Note, Mode::Off].into_iter().find(|m| value.as_str() == Some(m.word()))
    }
}

/// The guard's id: its rule alone, or `rule/part` where the rule file names the part that refused.
pub fn id(rule: &str, part: Option<&str>) -> String {
    match part.filter(|p| !p.is_empty() && *p != rule) {
        Some(part) => format!("{rule}/{part}"),
        None => rule.to_owned(),
    }
}

/// What a refusal says when it is only a note, and by whose word (`why`, [`OWNER_CHOICE`] here): its first sentence.
pub fn only_a_note(id: &str, why: &str, reason: &str) -> String {
    format!("[fleet {id}] only a note, {why}: {}", first_sentence(reason))
}

/// The first sentence of a refusal, without the tag and the `REFUSED:` it opens with.
fn first_sentence(reason: &str) -> &str {
    let mut text = reason.trim_start();
    if let Some((_, rest)) = text.strip_prefix('[').and_then(|t| t.split_once("] ")) {
        text = rest.trim_start();
    }
    if let Some((opens, rest)) = text.strip_prefix("REFUSED").and_then(|t| t.split_once(':')) {
        if opens.is_empty() || opens.starts_with(" (") && opens.ends_with(')') {
            text = rest.trim_start();
        }
    }
    // An opener that says only that it refused is no sentence a reader can use.
    text = text.strip_prefix("Refused. ").unwrap_or(text);
    let line = text.lines().next().unwrap_or("").trim_end();
    let ends = |(at, c): (usize, char)| {
        let after = line[at + c.len_utf8()..].strip_prefix(' ')?;
        (matches!(c, '.' | '!' | '?') && !after.starts_with(|n: char| n.is_lowercase())).then_some(at + c.len_utf8())
    };
    line.char_indices().find_map(ends).map_or(line, |end| &line[..end])
}

/// One refusal the owner's word took out: counted, and said when the guard is a note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnedDown {
    pub id: String,
    pub mode: Mode,
    /// The note's text; none for a guard that is off.
    pub said: Option<String>,
}

impl TurnedDown {
    fn split(&self) -> (Option<&str>, &str) {
        self.id.split_once('/').map_or((None, self.id.as_str()), |(rule, part)| (Some(rule), part))
    }

    /// The ledger row's reason: the bypass prefix, the mode, then the name a refusal of this guard is counted by.
    pub fn reason(&self, prefix: &str) -> String {
        format!("{prefix}{}.{}", self.mode.word(), self.split().1)
    }

    /// The ledger row's facts: the mode, and the rule when the reason names only its part.
    pub fn facts(&self) -> Vec<(&'static str, &str)> {
        let rule = self.split().0.map(|rule| ("rule", rule));
        std::iter::once(("mode", self.mode.word())).chain(rule).collect()
    }

    /// Count it for a guard outside the hook chain, which writes its own rows (fleetd-hooks settle/friction_rows.rs).
    #[cfg(unix)]
    pub fn count(&self, global_dir: &std::path::Path, prefix: &str, seat: Option<&str>) {
        let guard = self.split().0.unwrap_or(&self.id);
        let facts: BTreeMap<_, _> = self.facts().into_iter().collect();
        // Evidence never holds the call it counts.
        let _ = crate::friction::append(global_dir, serde_json::json!({"guard": guard, "seat": seat, "session": seat, "reason": self.reason(prefix), "facts": facts}));
    }
}

/// The setting's value as every guard reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuardModes(BTreeMap<String, Mode>);

impl GuardModes {
    pub fn of_value(value: Option<&Value>) -> Self {
        let named = value.and_then(Value::as_object).into_iter().flatten();
        Self(named.filter_map(|(id, mode)| Some((id.clone(), Mode::of(mode)?))).collect())
    }

    /// Whether he turned the guard `id` down. The id is matched whole: a rule's word never covers its named parts.
    pub fn names(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// What he said of the guard `id` alone.
    pub fn only(mut self, id: &str) -> Self {
        self.0.retain(|name, _| name == id);
        self
    }

    /// Every guard he turned down.
    pub fn ids(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }

    /// The refusal `reason` of the guard `id` when it stands; none when he turned that guard down, and then what is left
    /// of it is in `turned`.
    pub fn stands(&self, id: &str, reason: String, turned: &mut Vec<TurnedDown>) -> Option<String> {
        let Some(&mode) = self.0.get(id) else { return Some(reason) };
        let said = (mode == Mode::Note).then(|| only_a_note(id, OWNER_CHOICE, &reason));
        turned.push(TurnedDown { id: id.to_owned(), mode, said });
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: refusal: a value that is no mode, read as one, would leave a guard silent that nobody turned down
    #[test]
    fn only_the_two_words_turn_a_guard_down_and_only_the_one_named() {
        let modes = GuardModes::of_value(Some(&json!({"a": "note", "b": "off", "c": "OFF", "d": true, "file-write": "off"})));
        let mut turned = Vec::new();
        let mut stands = |id: &str| modes.stands(id, "[fab x] REFUSED (exit 1): One thing, e.g. this. Two.\nThree".into(), &mut turned).is_some();
        assert_eq!(["a", "b", "c", "d", "e", "file-write/destructive-git"].map(&mut stands), [false, false, true, true, true, true]);
        assert_eq!(turned[0].said.as_deref(), Some("[fleet a] only a note, by the owner's choice: One thing, e.g. this."));
        assert_eq!(turned[1].said, None);
        assert_eq!(only_a_note("a", "x", "Refused. Set work aside: this way. More."), "[fleet a] only a note, x: Set work aside: this way.");
        for broken in [json!("off"), json!(["a"]), json!(null)] {
            assert_eq!(GuardModes::of_value(Some(&broken)), GuardModes::default());
        }
    }
}
