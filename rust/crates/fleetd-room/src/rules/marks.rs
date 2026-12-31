//! What makes no row: how far somebody has read, and that he is here or typing.

use super::*;
use std::collections::BTreeSet;

/// Not past the last row there is: what comes later is unread.
pub(super) fn read(rules: &Rules, up_to: u64) -> Got<Decision> {
    say(Answer::Read {
        up_to: up_to.min(rules.head()),
    })
}

pub(super) fn signal(rules: &Rules, role: Role, room: &str, what: Signal) -> Got<Decision> {
    if what == Signal::Typing && role == Role::Viewer {
        return unseen();
    }
    let setup = &rules.project.setup;
    let team = [
        &setup.audience.owners,
        &setup.audience.members,
        &setup.audience.viewers,
    ];
    let people = team.into_iter().flatten().map(|id| (Sort::Person, id));
    let guests = setup.guests.list.keys().map(|id| (Sort::Guest, id));
    let fleets = setup.agents.list.iter().map(|a| (Sort::Fleet, &a.fleet_id));
    let Some(room) = setup.rooms.list.iter().find(|r| r.id == room) else {
        return unseen();
    };
    let to: BTreeSet<(Sort, &String)> = people
        .chain(guests)
        .chain(fleets)
        .filter(|(sort, id)| reads(setup, room, *sort, id, rules.ask.now))
        .collect();
    say(Answer::Signal {
        to: to.into_iter().map(|(sort, id)| (sort, id.clone())).collect(),
    })
}
