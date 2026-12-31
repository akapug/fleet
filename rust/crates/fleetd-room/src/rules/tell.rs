//! Who should hear of a row now. Homes supply facts, never proposed recipients.

use super::*;
use serde::Deserialize;
use std::borrow::Cow;

/// For a home delivering later, when a message may already have gone.
/// The room and audience are the home's books, not fields from a post.
#[derive(Deserialize)]
pub struct Tell<'a> {
    audience: Cow<'a, Audience>,
    room: Cow<'a, Room>,
    actor: Cow<'a, Actor>,
    said: Cow<'a, Said>,
    #[serde(default)]
    adds: Cow<'a, Adds>,
    #[serde(flatten)]
    history: History,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct History {
    /// Author of reply_to, or the root and all earlier thread writers.
    answered: Option<String>,
    thread: BTreeSet<String>,
    /// Mentions immediately before a body-changing edit. None for a no-op.
    before: Option<Vec<String>>,
    deleted: bool,
}

impl Tell<'_> {
    pub fn recipients(&self) -> Vec<Told> {
        let Self { audience, room, actor, said, adds, history } = self;
        if history.deleted
            || actor.sort == ActorSort::Service
            || !matches!(said.kind, Kind::Message | Kind::Card | Kind::Edit)
        {
            return vec![];
        }
        let direct = room.only.is_some()
            && (room.name.is_empty() || room.name.starts_with("dm:") || room.name.starts_with("adm:"));
        let automatic = adds
            .mark
            .as_ref()
            .and_then(|mark| mark.get("today"))
            .and_then(|today| today.get("by_itself"))
            .is_some_and(|v| !v.is_null() && v != false);
        let open_card = said.choices.as_ref().is_some_and(|c| !c.is_empty());
        let inline = adds.root.is_none() && said.reply_to.is_some() && said.meld.is_none() && !automatic;
        let mut seen = BTreeSet::new();
        let readers = [
            (&audience.owners, Role::Owner),
            (&audience.members, Role::Member),
            (&audience.viewers, Role::Viewer),
        ];
        let mut told = vec![];
        for (ids, role) in readers {
            for id in ids {
                if id == &actor.id
                    || blank(id)
                    || !is_in(room, id)
                    || !seen.insert(id)
                    || ["agent:", "system:", "guest:"]
                        .iter()
                        .any(|prefix| id.starts_with(prefix))
                {
                    continue;
                }
                let named = said.mentions.as_ref().is_some_and(|names| names.contains(id));
                let why = match said.kind {
                    Kind::Card if open_card && crate::people::may_answer(role) => Why::Card,
                    Kind::Edit if named && history.before.as_ref().is_some_and(|old| !old.contains(id)) => Why::Called,
                    Kind::Message if named => Why::Called,
                    Kind::Message if adds.root.is_some() && history.thread.contains(id) => Why::Answered,
                    Kind::Message if inline && history.answered.as_ref() == Some(id) => Why::Answered,
                    Kind::Message if direct => Why::Private,
                    _ => continue,
                };
                told.push(Told {
                    person: id.clone(),
                    why,
                });
            }
        }
        told
    }
}

pub(super) fn tell(rules: &Rules, entry: &Entry) -> Got<Vec<Told>> {
    let setup = &rules.project.setup;
    let Some(room) = setup.rooms.list.iter().find(|r| Some(&r.id) == entry.room_id.as_ref()) else {
        return Ok(vec![]);
    };
    let mut history = History::default();
    let message = |id: &str| rules.message(id, Some(&room.id));
    if entry.said.kind == Kind::Edit {
        if let Some(row) = entry.said.target.as_deref().and_then(message) {
            let look = rules.snap.looks.get(&row.n);
            let body = look.and_then(|l| l.body.as_ref()).or(row.said.body.as_ref());
            if entry.said.body.as_ref() != body {
                let old = look.and_then(|l| l.mentions.as_ref()).or(row.said.mentions.as_ref());
                history.before = Some(old.cloned().unwrap_or_default());
            }
        }
    } else if entry.said.kind == Kind::Message {
        if let Some(root) = entry.root() {
            if let Some(row) = rules.found(&Key::Number(root)) {
                history.thread.insert(row.actor.id.clone());
            }
            // Replies.by is only the last five. Ask the thread index, not the room feed.
            let rows = rules.rows(Range {
                scope: Scope::Thread {
                    room: room.id.clone(),
                    root,
                },
                after: root,
                before: entry.n,
                limit: entry.n.saturating_sub(root),
                back: false,
            })?;
            history.thread.extend(rows.iter().map(|row| row.actor.id.clone()));
        } else {
            history.answered = entry
                .said
                .reply_to
                .as_deref()
                .and_then(message)
                .map(|row| row.actor.id.clone());
        }
    }
    Ok(Tell {
        audience: Cow::Borrowed(&setup.audience),
        room: Cow::Borrowed(room),
        actor: Cow::Borrowed(&entry.actor),
        said: Cow::Borrowed(&entry.said),
        adds: Cow::Borrowed(&entry.adds),
        history,
    }
    .recipients())
}
