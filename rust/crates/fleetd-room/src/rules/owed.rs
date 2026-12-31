//! What was asked of one person or agent and stands unanswered. Reading is not answering.

use super::*;

fn today<'a>(row: &'a Entry, key: &str) -> Option<&'a serde_json::Value> {
    row.adds.mark.as_ref()?.get("today")?.get(key)
}

fn notice(row: &Entry) -> bool {
    row.actor.sort == ActorSort::Service || today(row, "notice").is_some_and(|v| v == true)
}

/// A home's restrictions on whom a row may call can narrow, never grant, access.
fn calls(row: &Entry, who: &str, pair: bool) -> bool {
    !["late", "outside_no_work"]
        .iter()
        .any(|key| today(row, key).is_some_and(|v| v == true))
        && (pair
            || today(row, "may_call").is_none_or(|v| {
                v.as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == who))
            }))
        && (row.actor.sort == ActorSort::Service
            || !row
                .adds
                .work
                .iter()
                .any(|item| matches!(item, WorkItem::Refused { agent_id, .. } if agent_id == who)))
}

/// Unanswered messages, oldest first, from a reader's current, unfiltered room page
/// (`feed: false`, including edits and work). Pass the room from that reader's Home;
/// this projection is not authority to read it. An older reply target outside the page
/// cannot establish an ask. The message keeps its id; show its current words from `looks`.
pub fn owed<'a>(room: &Room, who: &str, page: &'a Rows) -> Vec<&'a Entry> {
    if who.trim().is_empty() || !is_in(room, who) {
        return Vec::new();
    }
    let pair = room
        .only
        .as_ref()
        .is_some_and(|ids| ids.len() == 2 && ids[0] != ids[1]);
    let here = || {
        page.rows
            .iter()
            .filter(|row| row.room_id.as_ref() == Some(&room.id))
    };
    let mut mine = BTreeSet::new();
    let mut last = 0;
    let mut edits = BTreeMap::new();
    let mut closed = BTreeSet::new();
    for row in here() {
        if row.said.kind == Kind::Message && row.actor.id == who && !notice(row) {
            last = last.max(row.n);
            mine.insert(&row.id);
        }
        if let Some(target) = row.target().filter(|_| row.said.kind == Kind::Edit) {
            edits.insert(target, row);
        }
        for item in &row.adds.work {
            if let WorkItem::Closed { id, agent_id } = item {
                if agent_id == who {
                    closed.insert(id);
                }
            }
        }
    }
    here()
        .filter(|row| {
            if row.said.kind != Kind::Message || row.actor.id == who || row.n <= last {
                return false;
            }
            if let Some(look) = page.looks.get(&row.n) {
                if look.deleted_by.is_some()
                    || look.deleted_at.is_some()
                    || look.reactions.iter().any(|(sign, ids)| {
                        matches!(
                            sign.as_str(),
                            "done" | "\u{2705}" | "\u{2714}" | "\u{2714}\u{fe0f}"
                        ) && ids.iter().any(|id| id == who)
                    })
                {
                    return false;
                }
            }
            let current = edits.get(&row.n).copied().unwrap_or(row);
            if !calls(row, who, pair) || !calls(current, who, pair) {
                return false;
            }
            // An edit can replace the original call. Closing one agent's work never
            // closes the question for another person or agent on the same message.
            for item in current.adds.work.iter().chain(&row.adds.work) {
                match item {
                    WorkItem::Queued { agent_id, id } if agent_id == who => {
                        return !closed.contains(id)
                    }
                    WorkItem::Told { agent_id } if agent_id == who => return true,
                    _ => {}
                }
            }
            pair || current.said.mentions.iter().flatten().any(|id| id == who)
                || row
                    .said
                    .reply_to
                    .as_ref()
                    .is_some_and(|id| mine.contains(id))
        })
        .collect()
}
