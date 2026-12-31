//! The away headline of a project's lead, in the one room of the home that the word names as `notes=ROOM`: one message a
//! day, changed in place at each new headline. It calls nobody and asks nothing. Only the lead's own headline goes, and none
//! that quotes somebody or names a place on a computer; who gives it to the line leaves out private names and keys.

use crate::state::{Ours, Owed, State};
use crate::wire::Posted;
use crate::Join;
use fleetd_chat::ownerclock::OwnerClock;
use fleetd_room::wire::{PostBody, ProjectView};
use fleetd_room::{Kind, Said};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// For a project here: the seat that leads it, its headline of now or why it is held back, and the second it said that.
pub type Headline = Arc<dyn Fn(&str) -> Option<(String, Result<String, &'static str>, i64)> + Send + Sync>;

#[derive(Clone, Debug)]
pub struct MorningRead {
    pub lead: String,
    pub row_id: String,
    pub text: String,
    pub at: i64,
    pub held: Option<&'static str>,
}

/// For a project here: today's morning-note reply from its lead, if any.
pub type MorningSource = Arc<dyn Fn(&str) -> Option<MorningRead> + Send + Sync>;

/// What the home's posts of this kind stand under in what a line owes.
pub(crate) const WORK: &str = "notes";
pub(crate) const MORNING: &str = "morning-note";
/// Maximum sentences in a daily morning note.
const MORNING_MAX_SENTENCES: usize = 10;

/// What went last, kept with the line's state so that a text goes once also after a restart.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct Note {
    /// The owner's day of the message `id`.
    pub day: String,
    pub id: Option<String>,
    pub text: String,
    /// How often it was changed: each change has an id of its own.
    pub changes: u32,
    /// Changes the home refused that day: after the second, nothing more goes until the next.
    pub refused: u32,
    /// The day it was last said why a headline does not go.
    pub held: String,
}

impl Note {
    pub(crate) fn none(&self) -> bool {
        *self == Note::default()
    }

    /// The home has answered the post of this kind.
    pub(crate) fn sent(&mut self, post: &PostBody, refused: bool, posted: Option<Posted>) {
        match (post.said.kind == Kind::Edit, refused) {
            // The message is gone, or may not be changed: the headline goes as a new one.
            (true, true) => {
                (self.id, self.text) = (None, String::new());
                self.refused += 1;
                if self.refused > 1 {
                    eprintln!("fleetd room line: the home takes no change to a headline (does the line's key allow messages.edit?): no more of them today");
                }
            }
            (false, false) => self.id = posted.map(|posted| posted.event.id),
            _ => {}
        }
    }
}

/// The headline or morning note as it may stand in a room of others, or why it does not go. A text that quotes may hold the owner's words.
fn fit(text: &str) -> Result<String, &'static str> {
    let mut before = ' ';
    for c in text.chars() {
        let opens = matches!(c, '\'' | '\u{2018}') && (before.is_whitespace() || "([:".contains(before));
        if opens || "\"`\u{201c}\u{201d}\u{201e}\u{ab}\u{bb}".contains(c) {
            return Err("it quotes");
        }
        before = c;
    }
    let place = |word: &str| {
        let word = word.trim_matches(|c: char| "()[]{},;:.!?".contains(c));
        let slashes = word.matches('/').count();
        word.starts_with(['/', '~']) || word.contains('\\') || word.contains("://") || slashes > 1 || slashes == 1 && word.contains('.')
    };
    // No @ stays: nobody is called by a headline or morning note.
    let text = text.trim().replace('@', "");
    match () {
        () if text.starts_with('>') => Err("it quotes"),
        () if text.split_whitespace().any(place) => Err("it names a path"),
        () if text.is_empty() => Err("it says nothing"),
        () => Ok(text),
    }
}

/// One line in the log a day says that a headline stays here and why, never what it says. -> whether that was noted now.
fn held(note: &mut Note, day: &str, line: &str, why: &str) -> bool {
    if note.held == day {
        return false;
    }
    note.held = day.to_owned();
    eprintln!("fleetd room line {line}: the lead's headline does not go: {why}");
    true
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct Morning {
    /// The owner's day of the morning note that went (or was judged).
    pub day: String,
    pub id: Option<String>,
    pub text: String,
    /// The DM reply row ID last judged for `day`: we only re-judge when a newer reply stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged_row: Option<String>,
    /// Whether a morning note actually went out on `day`.
    #[serde(default)]
    pub sent: bool,
}

impl Morning {
    pub(crate) fn none(&self) -> bool {
        *self == Morning::default()
    }

    pub(crate) fn sent(&mut self, refused: bool, posted: Option<Posted>) {
        if !refused {
            self.id = posted.map(|p| p.event.id);
        }
    }
}

/// Cap `text` at `max` sentences on `.`, `!`, or `?` boundaries.
fn cap_sentences(text: &str, max: usize) -> String {
    let mut count = 0usize;
    let mut iter = text.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if matches!(ch, '.' | '!' | '?') {
            let boundary = iter.peek().is_none_or(|(_, next)| next.is_whitespace());
            if boundary {
                count += 1;
                if count >= max {
                    return text[..idx + ch.len_utf8()].trim().to_owned();
                }
            }
        }
    }
    text.trim().to_owned()
}

pub(crate) fn due_morning(
    state: &mut State,
    join: &Join,
    view: Option<&ProjectView>,
    ours: &Ours,
    morning: &MorningSource,
    store: &fleetd_chat::store::ChatStore,
    clock: &OwnerClock,
    now: i64,
) -> bool {
    let Some(room) = join.notes.as_deref() else {
        let before = state.owed.len();
        state.owed.retain(|owed| owed.work != MORNING);
        return state.owed.len() != before;
    };
    if state.owed.iter().any(|owed| owed.work == MORNING) {
        return false;
    }
    let day = clock.day(now);
    if state.morning.day == day && state.morning.sent {
        return false;
    }
    let there = view.iter().flat_map(|v| &v.rooms).find(|r| r.away.is_none() && (r.id == room || r.name.eq_ignore_ascii_case(room)));
    let Some(there) = there else { return false };
    let Some(read) = morning(&join.project) else { return false };
    if state.morning.day == day && state.morning.judged_row.as_deref() == Some(read.row_id.as_str()) {
        return false;
    }
    let Some(agent) = ours.seats.iter().find(|(_, seat)| seat.eq_ignore_ascii_case(&read.lead)).map(|(agent, _)| agent.clone()) else {
        return false;
    };
    let clean = match read.held {
        Some(kind) => Err(kind),
        None => fit(&read.text),
    };
    let text = match clean {
        Ok(clean) => cap_sentences(&clean, MORNING_MAX_SENTENCES),
        Err(kind) => {
            state.morning = Morning { day: day.clone(), id: None, text: String::new(), judged_row: Some(read.row_id.clone()), sent: false };
            fleetd_chat::morning_note::tell_held(store, &join.project, &read.lead, &day, &read.row_id, kind);
            return true;
        }
    };
    let hash = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::sha256(&[text.as_bytes()]));
    let said = Said { kind: Kind::Message, agent_id: Some(agent.clone()), body: Some(format!("{}: {text}", clock.when_epoch(read.at))), ..Said::default() };
    let request_id = format!("morning-note-{day}-{}", &hash[..12]);
    state.morning = Morning { day, id: None, text, judged_row: Some(read.row_id), sent: true };
    state.owe(Owed { project: ours.project.clone(), room: there.id.clone(), agent, work: MORNING.into(), post: PostBody { request_id, said, mark: None }, from: None });
    true
}

/// Writes down what is to go, if anything.
/// -> whether the state changed.
pub(crate) fn due(state: &mut State, join: &Join, view: Option<&ProjectView>, ours: &Ours, headline: &Headline, clock: &OwnerClock, now: i64) -> bool {
    let Some(room) = join.notes.as_deref() else {
        // The word was taken out: what has not gone yet does not go.
        let before = state.owed.len();
        state.owed.retain(|owed| owed.work != WORK);
        return state.owed.len() != before;
    };
    if state.owed.iter().any(|owed| owed.work == WORK) {
        return false;
    }
    // A home that has not been looked at says nothing of its rooms yet.
    let Some(view) = view else { return false };
    let day = clock.day(now);
    let there = view.rooms.iter().find(|r| r.away.is_none() && (r.id == room || r.name.eq_ignore_ascii_case(room)));
    let Some(there) = there else { return held(&mut state.note, &day, &join.name, "no such room there") };
    let Some((lead, text, at)) = headline(&join.project) else { return false };
    let Some(agent) = ours.seats.iter().find(|(_, seat)| seat.eq_ignore_ascii_case(&lead)).map(|(agent, _)| agent.clone()) else {
        return held(&mut state.note, &day, &join.name, "its lead is no agent of ours there");
    };
    let note = &mut state.note;
    let text = match text.and_then(|text| fit(&text)) {
        Ok(text) => text,
        Err(why) => return held(note, &day, &join.name, why),
    };
    if note.day != day {
        (note.id, note.refused) = (None, 0);
    }
    // A stream of new messages is what this kind must never be.
    if note.text == text || note.refused > 1 {
        return false;
    }
    let hash = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::sha256(&[text.as_bytes()]));
    let said = Said { agent_id: Some(agent.clone()), body: Some(format!("{}: {text}", clock.when_epoch(at))), ..Said::default() };
    let (request_id, said) = match note.id.clone() {
        Some(id) => {
            note.changes += 1;
            (format!("headline-change-{}-{id}", note.changes), Said { kind: Kind::Edit, target: Some(id), ..said })
        }
        None => (format!("headline-{day}-{}", &hash[..12]), Said { kind: Kind::Message, ..said }),
    };
    (note.day, note.text) = (day, text);
    state.owe(Owed { project: ours.project.clone(), room: there.id.clone(), agent, work: WORK.into(), post: PostBody { request_id, said, mark: None }, from: None });
    true
}
