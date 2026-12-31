//! A Fleet that is here for a time ([`Visit`]). It stands in the rooms it was let into and in no other, reads what was said
//! since it came, answers who calls it, and calls the agents of its hosts only when it was let in so. Every request asks
//! here whether its time is over: no clock has to end it first.

use super::*;

/// The rule a refused call names.
pub(super) const RULE: &str = "visit";

impl Visit {
    pub(super) fn runs(&self, now: u64) -> bool {
        now < self.until
    }
    pub(super) fn has(&self, room: &str) -> bool {
        self.rooms.iter().any(|named| named == room)
    }
}

/// Whether the time of a visitor is not over; true for who belongs here.
pub(super) fn runs(visit: &Option<Visit>, now: u64) -> bool {
    visit.as_ref().is_none_or(|visit| visit.runs(now))
}

/// Whether this agent stands in this room now.
pub(super) fn stands(agent: &Agent, room: &Room, now: u64) -> bool {
    is_in(room, &agent.id) && agent.visit.as_ref().is_none_or(|visit| visit.runs(now) && visit.has(&room.id))
}

/// What a visitor's agent may not post: it asks no question that waits on its hosts' page, and pins nothing there.
pub(super) fn refuse(rules: &Rules, post: &Post) -> Got<()> {
    match post {
        Post::Card { .. } | Post::Pin { .. } if rules.ask.caller.visit.is_some() => unseen(),
        _ => Ok(()),
    }
}

/// Whether a visitor calls an agent that is not its own, and may not.
pub(super) fn may_not_call(rules: &Rules, agent: &Agent) -> bool {
    let caller = &rules.ask.caller;
    caller.visit.as_ref().is_some_and(|visit| !visit.may_call) && agent.fleet_id != caller.id
}

/// Takes the words from what a visitor gets that are not for it: of a row from before it came, of a later one about a message,
/// a card or a vote from before, and of a row about the whole project. The row itself stays, so that no page and no line has a hole; one that
/// calls an agent of its own keeps its words.
pub(super) fn cover(project: &Project, caller: &Caller, rows: Vec<&mut Entry>) {
    let Some(visit) = &caller.visit else { return };
    let its_own = |id: &String| project.setup.agents.list.iter().any(|a| a.id == *id && a.fleet_id == caller.id);
    for row in rows {
        let vote = row.said.rest.get("vote_id").and_then(|id| id.as_str());
        let about = row.target().into_iter().chain(row.said.card_id.as_deref().and_then(number_of)).chain(vote.and_then(number_of));
        let older = std::iter::once(row.n).chain(about).any(|n| n <= visit.after);
        let calls_it = row.adds.work.iter().any(|item| matches!(item, WorkItem::Queued { agent_id, .. } if its_own(agent_id)));
        if (older && !calls_it) || row.room_id.is_none() {
            edit::take_words(row);
            (row.adds.body, row.adds.reason, row.said.choice, row.said.choices) = (None, None, None, None);
        }
    }
}
