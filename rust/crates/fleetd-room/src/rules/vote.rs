//! Advisory only. The opening row freezes the electorate and rule. A ballot logs just one replacement;
//! the home computes the result at read time, without a timer, closing write or agent call.
use super::*;

const PER_ROOM: usize = 16;

pub(super) fn open(
    rules: &Rules,
    room: &str,
    body: &str,
    choices: &[String],
    until: u64,
    entry: &mut Entry,
) -> Got<()> {
    let now = rules.ask.now;
    check(
        until > now && until - now <= 7 * 24 * HOUR_MS,
        "until is a time in the next 7 days",
    )?;
    check(
        !blank(body) && body.len() <= SHORT_MAX,
        "a question has words, at most 2 KB",
    )?;
    let distinct: BTreeSet<_> = choices.iter().map(|s| s.trim()).collect();
    check(
        (2..=10).contains(&choices.len()) && !distinct.contains("") && distinct.len() == choices.len(),
        "a vote has 2 to 10 distinct, nonempty choices",
    )?;

    // Keep recent results, but never displace an open question. Older votes remain in the room log.
    let here = rules.project.votes.iter().filter(|(_, vote)| vote.room_id == room);
    if here.clone().count() >= PER_ROOM {
        let closed = here.filter(|(_, vote)| vote.until <= now);
        let Some((id, _)) = closed.min_by_key(|(_, vote)| (vote.until, vote.n)) else {
            return bad("at most 16 open votes in a room");
        };
        entry.kept.change.votes.insert(id.clone(), None);
    }
    let setup = &rules.project.setup;
    let Some(place) = setup.rooms.list.iter().find(|r| r.id == room) else {
        return unseen();
    };
    let team = &setup.audience;
    let eligible = team
        .owners
        .iter()
        .chain(&team.members)
        .filter(|id| is_in(place, id))
        .cloned()
        .collect();
    let mode = match rules.project.rules.value(&TEAM_DECISION) {
        "one" => DecisionMode::One,
        "majority" => DecisionMode::Majority,
        "unanimous" => DecisionMode::Unanimous,
        _ => return bad("unknown team decision rule"),
    };
    let vote = Vote {
        n: entry.n,
        room_id: room.into(),
        body: body.into(),
        choices: choices.to_vec(),
        until,
        mode,
        opener: entry.actor.id.clone(),
        eligible,
        ballots: BTreeMap::new(),
    };
    entry.kept.change.votes.insert(entry.id.clone(), Some(vote));
    Ok(())
}

pub(super) fn cast(rules: &Rules, room: &str, id: &str, choice: &str, entry: &mut Entry) -> Got<()> {
    let Some(vote) = rules.project.votes.get(id) else {
        return unseen();
    };
    if vote.room_id != room || !vote.eligible.contains(&entry.actor.id) {
        return unseen();
    }
    check(rules.ask.now < vote.until, "voting has ended")?;
    let Some(index) = vote.choices.iter().position(|c| c.trim() == choice.trim()) else {
        return bad("not one of the choices");
    };
    entry.kept.change.ballot = Some((id.to_owned(), index));
    Ok(())
}

pub(super) fn result(vote: &Vote, counts: &[usize], now: u64) -> (VoteStatus, Option<String>) {
    use VoteStatus::*;
    if now < vote.until {
        return (Open, None);
    }
    let most = counts.iter().copied().max().unwrap_or(0);
    if most == 0 {
        return (NoVotes, None);
    }
    let winner = |i: usize| match vote.choices.get(i) {
        Some(choice) => (Winner, Some(choice.clone())),
        None => (NoConsensus, None),
    };
    if vote.mode == DecisionMode::One {
        return vote
            .ballots
            .get(&vote.opener)
            .copied()
            .map_or((NoConsensus, None), winner);
    }
    let mut leaders = counts.iter().enumerate().filter(|(_, count)| **count == most);
    let Some((first, _)) = leaders.next() else {
        return (NoVotes, None);
    };
    if leaders.next().is_some() {
        return (Tie, None);
    }
    let needed = if vote.mode == DecisionMode::Majority {
        vote.eligible.len() / 2 + 1
    } else {
        vote.eligible.len()
    };
    if most >= needed {
        winner(first)
    } else {
        (NoConsensus, None)
    }
}

pub(super) fn standing(rules: &Rules, rooms: &[Room]) -> Vec<VoteView> {
    let me = &rules.ask.caller;
    let mut visible: Vec<_> = rules
        .project
        .votes
        .iter()
        .filter(|(_, vote)| vote.n > rules.came() && rooms.iter().any(|r| r.id == vote.room_id))
        .collect();
    visible.sort_by_key(|(_, vote)| vote.n);
    visible
        .into_iter()
        .map(|(id, vote)| {
            let mut counts = vec![0; vote.choices.len()];
            let mut ballots = Vec::new();
            let mut mine = None;
            for (by, &i) in &vote.ballots {
                let Some((choice, count)) = vote.choices.get(i).zip(counts.get_mut(i)) else { continue };
                *count += 1;
                if me.sort == Sort::Person && by == &me.id {
                    mine = Some(choice.clone());
                }
                ballots.push(VoteBallot { by: by.clone(), choice: choice.clone() });
            }
            let (status, winner) = result(vote, &counts, rules.ask.now);
            let can_vote = status == VoteStatus::Open
                && by_hand(me)
                && vote.eligible.contains(&me.id)
                && matches!(rules.role(Some(&vote.room_id)), Some(Role::Owner | Role::Member));
            VoteView {
                vote_id: id.clone(),
                room_id: vote.room_id.clone(),
                body: vote.body.clone(),
                choices: vote.choices.clone(),
                until: vote.until,
                mode: vote.mode,
                eligible: vote.eligible.len(),
                can_vote,
                decider: (vote.mode == DecisionMode::One).then(|| vote.opener.clone()),
                counts,
                mine,
                status,
                winner,
                ballots,
            }
        })
        .collect()
}

pub(super) fn drop_gone(rules: &Rules, after: &Setup, entry: &mut Entry) {
    for (id, vote) in &rules.project.votes {
        if !after.rooms.list.iter().any(|r| r.id == vote.room_id) {
            entry.kept.change.votes.insert(id.clone(), None);
        }
    }
}
