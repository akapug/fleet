//! `inject.seat_keeps`: the kinds of fleet text one seat is for, a word per seat, `SEAT=kind+kind` (`SEAT=none` keeps none).
//! A seat no word names keeps everything, as before. The kinds are `inject.lean_keeps`'s (store, who, nudges, brief,
//! posture, phase, state, reflex) and, for text that setting never filtered: mood (the mood ask and its stale page),
//! refocus, directives (the open owner-directives list), aftlog, reach (the second say of a row seen and not answered),
//! hand (the lead's hand hint and orchestrator line) and rules (page one and the rules carried over a compaction).
//! Never a kind, so never dropped: a refusal, a row's delivery, the owner's words and the away notice.
//! It is here, below every crate that says one of these, so they all read one word one way.

use std::collections::BTreeSet;

use serde_json::Value;

pub const KEY: &str = "inject.seat_keeps";

/// The kinds `seat` keeps by its word, or None when no word names it. The name is matched whole, without case.
pub fn of<'a>(words: impl IntoIterator<Item = &'a str>, seat: &str) -> Option<BTreeSet<String>> {
    let seat = seat.trim();
    let kinds = words.into_iter().filter_map(|w| w.split_once('=')).find(|(name, _)| !seat.is_empty() && name.trim().eq_ignore_ascii_case(seat))?.1;
    Some(kinds.split('+').map(str::trim).filter(|k| !k.is_empty() && *k != "none").map(str::to_ascii_lowercase).collect())
}

/// [`of`] over the setting's value as a settings map holds it.
pub fn of_value(value: Option<&Value>, seat: Option<&str>) -> Option<BTreeSet<String>> {
    of(value?.as_array()?.iter().filter_map(Value::as_str), seat?)
}

/// Whether `seat` has a word and it leaves `kind` out.
pub fn drops<'a>(words: impl IntoIterator<Item = &'a str>, seat: &str, kind: &str) -> bool {
    of(words, seat).is_some_and(|kept| !kept.contains(kind))
}
