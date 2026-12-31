//! Answers that leave the feed and stand under the message they began at.

use super::*;

const NAMED: usize = 5;

pub(super) fn read(rules: &Rules, room: &str, root: &str, page: &Page) -> Got<Decision> {
    let keys = keys_of(root);
    rules.want(&keys)?;
    let is_it = |row: &&Entry| {
        row.id == root && row.room_id.as_deref() == Some(room) && row.adds.root.is_none() && row.n > rules.came()
    };
    let Some(root) = keys.iter().filter_map(|key| rules.found(key)).find(is_it) else {
        return unseen();
    };
    let mut answers = rules.page(
        Scope::Thread {
            room: room.to_owned(),
            root: root.n,
        },
        page,
    )?;
    answers
        .looks
        .extend(rules.looks(std::slice::from_ref(root)));
    say(Answer::Thread {
        root: Box::new(root.clone()),
        answers,
    })
}

/// Whom a person's words in a thread speak to though they name nobody: the agent that spoke last in it before him. After a
/// person nobody is meant, for two people talk; and nobody hears a caller who may not call.
pub(super) fn speaks_to(rules: &Rules, role: Role, entry: &Entry) -> Option<String> {
    let (said, setup) = (&entry.said, &rules.project.setup);
    let person = matches!(role, Role::Owner | Role::Member) && rules.may_call(role);
    if !person
        || said.meld.is_some()
        || said
            .mentions
            .as_ref()
            .is_some_and(|named| !named.is_empty())
        || rules.project.rules.value(&THREAD_REPLY) != "last_agent"
    {
        return None;
    }
    let root = rules.found(&Key::Number(entry.root()?))?;
    let mut words = setup.calls();
    for person in people_keys(setup) {
        words.entry(person).or_insert(None);
    }
    if !names::named(&words, said.body.as_deref().unwrap_or("")).is_empty() {
        return None;
    }
    let look = rules.snap.looks.get(&root.n);
    let spoke = look.and_then(|look| look.replies.as_ref());
    let before = spoke
        .into_iter()
        .flat_map(|replies| replies.by.iter().rev());
    let last = before
        .chain([&root.actor.id])
        .find(|id| **id != entry.actor.id)?;
    let agent = setup.agents.list.iter().find(|agent| agent.id == *last)?;
    Some(agent.id.clone())
}

/// The root after an answer, or after one was taken away. Who answered stays named.
pub(super) fn fold(mut look: Look, entry: &Entry) -> Look {
    let mut replies = look.replies.take().unwrap_or_default();
    if entry.said.kind == Kind::Delete {
        replies.count = replies.count.saturating_sub(1);
    } else {
        (replies.count, replies.last_at) = (replies.count + 1, entry.at);
        replies.by.retain(|id| *id != entry.actor.id);
        replies.by.push(entry.actor.id.clone());
        if replies.by.len() > NAMED {
            replies.by.remove(0);
        }
    }
    look.replies = Some(replies).filter(|replies| replies.count > 0);
    look
}
