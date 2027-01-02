//! New words for a message, or none.

use super::*;

/// `post` is an edit or a delete of the message `target`; what it adds goes into `entry`.
pub(super) fn decide(
    rules: &Rules,
    role: Role,
    post: &Post,
    target: &Entry,
    entry: &mut Entry,
) -> Got<()> {
    let own = target.actor.sort == entry.actor.sort && target.actor.id == entry.actor.id;
    match post {
        Post::Edit { body, mentions, .. } if own => {
            check(!blank(body), "an empty message")?;
            ask_again(rules, role, target, (body, mentions), entry);
            Ok(())
        }
        Post::Delete { .. } if own || keeps_order(rules, role, target) => {
            // Nobody owes an answer to words that are gone.
            for (id, _) in rules.project.waiting.iter().filter(|(_, w)| w.n == target.n) {
                entry.kept.change.waiting.insert(id.clone(), None);
            }
            for (id, work) in rules
                .project
                .work
                .iter()
                .filter(|(_, w)| w.message == target.id)
            {
                end_work(id, work, entry);
            }
            Ok(())
        }
        _ => unseen(),
    }
}

/// A person's new words for a message are a new question to each agent it called, once that has answered the old ones or its
/// Fleet has copied them; work that nobody took yet is taken with the new words. An agent that he names only now is called
/// now. What is still open of the old words ends here, so that an agent owes one answer however often he changes them.
fn ask_again(
    rules: &Rules,
    role: Role,
    target: &Entry,
    new: (&String, &Vec<String>),
    entry: &mut Entry,
) {
    let (body, named) = new;
    let look = rules.snap.looks.get(&target.n);
    let stood = look
        .and_then(|look| look.body.as_ref())
        .or(target.said.body.as_ref());
    let room = target.room_id.as_deref().unwrap_or("");
    if matches!(role, Role::Fleet | Role::Service) || stood == Some(body) {
        return;
    }
    let may = rules.may_call(role);
    let work = rules.project.work.iter();
    let open: Vec<(&String, &Work)> = work.filter(|(_, w)| w.message == target.id).collect();
    let asks = |id: &String| {
        let was = |queued: bool| {
            target.adds.work.iter().any(move |item| match item {
                WorkItem::Queued { agent_id, .. } => queued && agent_id == id,
                WorkItem::Refused { agent_id, .. } => !queued && agent_id == id,
                _ => false,
            })
        };
        // Where a rule refused the call before and still does, that stands there already.
        let meant = (may && was(true)) || (named.contains(id) && (may || !was(false)));
        meant && open.iter().all(|(_, w)| w.accepted || w.agent_id != *id)
    };
    let agents = rules.project.setup.agents.list.iter().map(|a| &a.id);
    let again: Vec<String> = agents
        .filter(|id| rules.in_room(room, id) && asks(id))
        .cloned()
        .collect();
    if again.is_empty() {
        return;
    }
    rules.call_agents(role, &again, room, None, entry);
    for (id, work) in open
        .into_iter()
        .filter(|(_, w)| may && again.contains(&w.agent_id))
    {
        end_work(id, work, entry);
    }
}

/// An owner may take away what others said, by his own hand and not in a private talk.
fn keeps_order(rules: &Rules, role: Role, target: &Entry) -> bool {
    let me = &rules.ask.caller;
    let private = |r: &Room| target.room_id.as_ref() == Some(&r.id) && r.only.is_some();
    role == Role::Owner && by_hand(me) && !rules.project.setup.rooms.list.iter().any(private)
}

/// All a caller said in this row; who said it, when and to what stays.
pub(super) fn take_words(row: &mut Entry) {
    (row.said.body, row.said.mentions, row.adds.mark) = (None, None, None);
    row.said.attachments.clear();
    row.said.rest.clear();
    row.adds.rest.clear();
}

/// For the home, that keeps no words which are gone: takes out of `row`, a message or an edit of it, what nobody can see any
/// more now that the message looks like `now`. The `newest` edit holds the words that stand. -> whether there was anything.
pub fn take_gone_words(row: &mut Entry, now: &Look, newest: bool) -> bool {
    let kept = row.clone();
    if now.deleted_by.is_some() {
        take_words(row);
        carry::take_words(row);
    } else if now.body.is_some() && !newest && matches!(row.said.kind, Kind::Message | Kind::Edit) {
        row.said.body = None;
    }
    *row != kept
}

pub(super) fn fold(look: Look, entry: &Entry) -> Look {
    if entry.said.kind == Kind::Edit {
        Look {
            body: entry.said.body.clone(),
            edited_at: Some(entry.at),
            mentions: Some(entry.said.mentions.clone().unwrap_or_default()),
            ..look
        }
    } else {
        // The thread under it stays.
        Look {
            deleted_by: Some(entry.actor.id.clone()),
            deleted_at: Some(entry.at),
            replies: look.replies,
            ..Look::default()
        }
    }
}
