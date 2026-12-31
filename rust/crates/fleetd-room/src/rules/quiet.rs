//! A mute: an owner or a member silences one agent in one room for a time. What it says of itself is refused; work it
//! already had still ends, and what comes back to it is still given.

use super::*;

/// The rule a refused call names.
pub(super) const RULE: &str = "quiet";
const LONGEST_MS: u64 = 7 * 24 * HOUR_MS;

/// Where the mute of an agent in a room stands in [`Project::quiet`].
fn place(room: &str, agent: &str) -> String {
    format!("{}{agent}", pairs_in(room))
}

/// Until when the agent is quiet in the room; none when it is not.
pub(super) fn until(rules: &Rules, room: &str, agent: &str) -> Option<u64> {
    let held = rules.project.quiet.get(&place(room, agent)).copied();
    held.filter(|until| rules.ask.now < *until)
}

/// Of `rooms`, those with a quiet agent: each such agent to until when.
pub(super) fn standing(rules: &Rules, rooms: &[Room]) -> BTreeMap<String, BTreeMap<String, u64>> {
    let of = |room: &Room| {
        let agents = rules.project.setup.agents.list.iter();
        let quiet: BTreeMap<_, _> = agents.filter_map(|a| Some((a.id.clone(), until(rules, &room.id, &a.id)?))).collect();
        (!quiet.is_empty()).then(|| (room.id.clone(), quiet))
    };
    rooms.iter().filter_map(of).collect()
}

/// Sets, renews or with 0 ends a mute, and forgets those whose time is over.
pub(super) fn decide(rules: &Rules, room: &str, agent: &str, until: u64, entry: &mut Entry) -> Got<()> {
    let known = rules.project.setup.agents.list.iter().any(|a| a.id == agent);
    check(known && rules.in_room(room, agent), "agent_id: no such agent in this room")?;
    let now = rules.ask.now;
    let ahead = until > now && until - now <= LONGEST_MS;
    check(until == 0 || ahead, "until is a time in the next 7 days, or 0")?;
    // A mark is the caller's words too.
    entry.adds.mark = None;
    let over = rules.project.quiet.iter().filter(|(_, until)| **until <= now);
    entry.kept.change.quiet.extend(over.map(|(at, _)| (at.clone(), None)));
    entry.kept.change.quiet.insert(place(room, agent), Some(until).filter(|u| *u > 0));
    Ok(())
}

/// Refuses what a quiet agent says anew. `open`: the post speaks of work it still has, so a reply ends it.
pub(super) fn refuse_new(rules: &Rules, room: &str, post: &Post, open: bool, actor: &Actor) -> Got<()> {
    let new = match post {
        Post::Message { .. } => !open,
        Post::Card { .. } | Post::Edit { .. } | Post::React { .. } | Post::Pin { .. } => true,
        _ => false,
    };
    match until(rules, room, &actor.id) {
        Some(until) if new && actor.sort == ActorSort::Agent => {
            no(Refusal::Quiet { name: actor.name.clone(), until })
        }
        _ => Ok(()),
    }
}

/// A mute whose room or agent is gone, or whose agent is out of the room, goes with it.
pub(super) fn drop_gone(rules: &Rules, after: &Setup, entry: &mut Entry) {
    let stands: BTreeSet<String> = (after.rooms.list.iter())
        .flat_map(|room| {
            let here = after.agents.list.iter().filter(|a| is_in(room, &a.id));
            here.map(|a| place(&room.id, &a.id))
        })
        .collect();
    let gone = rules.project.quiet.keys().filter(|at| !stands.contains(*at));
    entry.kept.change.quiet.extend(gone.map(|at| (at.clone(), None)));
}
