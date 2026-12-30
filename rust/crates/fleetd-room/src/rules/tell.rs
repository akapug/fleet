//! Who should hear of a row now. The rules say it once, here, for every home.

use super::*;

/// The people who may read `room`, as the audience lists them: owners first, then members, then viewers, and the guests
/// opened to that room. Each stands once.
fn readers(rules: &Rules, room: &Room) -> Vec<String> {
    let setup = &rules.project.setup;
    let audience = &setup.audience;
    let people = audience
        .owners
        .iter()
        .chain(&audience.members)
        .chain(&audience.viewers)
        .map(|id| (id, Sort::Person))
        .chain(setup.guests.list.keys().map(|id| (id, Sort::Guest)));
    let mut read = Vec::new();
    for (id, sort) in people {
        if !read.iter().any(|held| held == id) && reads(setup, room, sort, id) {
            read.push(id.clone());
        }
    }
    read
}

/// Who should hear of `entry`: a row of a room, and nothing else. Each person once, by the first reason that fits him;
/// never the one who speaks.
pub(super) fn tell(rules: &Rules, entry: &Entry) -> Vec<Told> {
    let room = match (&entry.said.kind, entry.room_id.as_deref()) {
        (Kind::Message | Kind::Card, Some(id)) => rules
            .project
            .setup
            .rooms
            .list
            .iter()
            .find(|room| room.id == id),
        _ => None,
    };
    let Some(room) = room else {
        return Vec::new();
    };
    // The row he answers, when it stands here: its own actor is told of the answer.
    let answered = entry
        .said
        .reply_to
        .as_deref()
        .and_then(|id| rules.message(id, entry.room_id.as_deref()))
        .map(|row| row.actor.id.clone());
    let audience = &rules.project.setup.audience;
    readers(rules, room)
        .into_iter()
        .filter(|person| *person != entry.actor.id)
        .filter_map(|person| {
            let why = if entry
                .said
                .mentions
                .as_ref()
                .is_some_and(|named| named.contains(&person))
            {
                Why::Called
            } else if answered.as_deref() == Some(person.as_str()) {
                Why::Answered
            } else if room.only.is_some() {
                Why::Private
            } else if entry.said.kind == Kind::Card
                && (audience.owners.contains(&person) || audience.members.contains(&person))
            {
                Why::Card
            } else {
                return None;
            };
            Some(Told { person, why })
        })
        .collect()
}
