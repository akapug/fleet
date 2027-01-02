//! Whom an @word calls. Ids stand once, names need not: a word that is a person's calls no agent, else it is the first
//! agent's that bears it, as its id or as its name; every other is called by its other word. The rules say it once, here,
//! for every home.

use super::{norm_key, people_keys};
use crate::types::*;

/// What an agent is called by: its id, its name, and whether it is of the home's own Fleet, which goes before the others.
type Named<'a> = (&'a str, &'a str, bool);

/// Every word that stands for an agent here, the way [`word_key`] writes it, and the id it calls; None where the word is a
/// person's. `agents` come as they stand, who came first before the others.
pub fn calls<'a>(agents: impl Iterator<Item = Named<'a>>, people: &[String]) -> Calls {
    let mut agents: Vec<Named> = agents.collect();
    agents.sort_by_key(|agent| !agent.2);
    let mut calls = Calls::new();
    for (id, name, _) in agents {
        for word in [name, id]
            .map(word_key)
            .into_iter()
            .filter(|w| !w.is_empty())
        {
            let its = (!people.contains(&word)).then(|| id.to_owned());
            calls.entry(word).or_insert(its);
        }
    }
    calls
}

impl Setup {
    /// [`calls`] of this project. Of people only the ids are known here: a home that knows their names adds
    /// [`leave_to_people`].
    pub fn calls(&self) -> Calls {
        self.calls_for(&self.agents.list)
    }

    /// Resolve competing names only among agents visible to this reader.
    pub fn calls_for(&self, agents: &[Agent]) -> Calls {
        calls(
            agents.iter().map(|a| (a.id.as_str(), a.name.as_str(), a.fleet_id == LOCAL_FLEET_ID)),
            &people_keys(self),
        )
    }
}

/// The words a home knows as its people's names call no agent.
pub fn leave_to_people(calls: &mut Calls, people: &[String]) {
    for name in people {
        if let Some(held) = calls.get_mut(&word_key(name)) {
            *held = None;
        }
    }
}

/// A name or an id as the words of [`Calls`] are written.
pub fn word_key(word: &str) -> String {
    norm_key(word)
}

/// What stands behind this word at the beginning of `text`, where a space of it may be written as a dash.
fn after<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let mut rest = text.chars();
    let same = |(w, t): (char, char)| w == t || (w == ' ' && t == '-');
    let read = word
        .chars()
        .all(|w| rest.next().is_some_and(|t| same((w, t))));
    read.then(|| rest.as_str())
}

/// The agents that `text` calls with an @, each once, the longest word first: "@Baker Two" does not call Baker.
/// Quoted code is for the caller to take out before.
pub fn called(calls: &Calls, text: &str) -> Vec<String> {
    let mut ids = vec![];
    for id in named(calls, text).into_iter().flatten() {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// What each @word of `text` stands for in `calls`, in their order; a word that is not there is left out.
pub(super) fn named(calls: &Calls, text: &str) -> Vec<Option<String>> {
    let text = text.to_lowercase();
    matches(calls, &text).filter_map(|(_, id)| id.cloned()).collect()
}

/// An address-shaped word missing from the roster, not a word the roster explicitly reserves.
/// Quoted code is for the caller to take out before.
pub fn has_unlisted_call(calls: &Calls, text: &str) -> bool {
    if !text.contains('@') { return false; }
    let text = text.to_lowercase();
    let unlisted = matches(calls, &text).any(|(after, id)| id.is_none() && after.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
    unlisted
}

fn matches<'a, 't>(calls: &'a Calls, text: &'t str) -> impl Iterator<Item = (&'t str, Option<&'a Option<String>>)> {
    // Not in scripts that write no space after a name.
    let letter = |c: char| c == '_' || (c.is_alphanumeric() && c < '\u{2E80}');
    text.match_indices('@').filter_map(move |(at, _)| {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| letter(c) || matches!(c, '.' | '-')) {
            return None;
        }
        let rest = &text[at + 1..];
        let ends = |rest: &str| {
            let mut next = rest.chars();
            match next.next() {
                Some('.' | '-' | ':' | '/') => !next.next().is_some_and(letter),
                next => !next.is_some_and(letter),
            }
        };
        let word = calls.iter().filter(|(word, _)| after(rest, word).is_some_and(ends));
        Some((rest, word.max_by_key(|(word, _)| word.len()).map(|(_, id)| id)))
    })
}

/// The word that calls this agent and no other: its name, else its id. None when both call somebody else.
pub fn call_word<'a>(calls: &Calls, id: &'a str, name: &'a str) -> Option<&'a str> {
    let its_own = |word: &&str| {
        calls
            .get(&word_key(word))
            .is_some_and(|held| held.as_deref() == Some(id))
    };
    [name, id].into_iter().find(its_own)
}

/// How a page writes who said something: an agent, guest or service whose name is a person's (`people`, small letters) or
/// another agent's has its sort and its id beside it, so that nobody takes it for the other one.
pub fn shown(calls: &Calls, people: &[String], sort: &ActorSort, id: &str, name: &str) -> String {
    let sort = match sort {
        ActorSort::Person => return name.to_owned(),
        ActorSort::Agent => "agent",
        ActorSort::Guest => "guest",
        ActorSort::Service => "service",
        ActorSort::Fleet => "Fleet",
        ActorSort::Other(sort) => sort,
    };
    let word = word_key(name);
    if !people.contains(&word)
        && calls
            .get(&word)
            .is_none_or(|held| held.as_deref() == Some(id))
    {
        return name.to_owned();
    }
    format!("{name} ({sort} {id})")
}
