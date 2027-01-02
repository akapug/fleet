//! The signs under a message and its pin, as its [`Look`] has them now, and his press on one.

use super::*;

const PIN: &str = "\u{1f4cc}";

/// The signs he may press in a shared room, of those this console offers; none is drawn while there are none.
pub(crate) fn offered(signs: &[String]) -> Vec<String> {
    let mut all = signs.to_vec();
    all.push(PIN.into());
    all
}

/// Each sign with how many set it, and each with the names of those: `reacts` and `reactors` of [`room_view`](ChatPage::room_view).
pub(super) fn signs(look: Option<&Look>, name_of: &dyn Fn(&str) -> String) -> (Value, Value) {
    let Some(look) = look.filter(|l| !l.reactions.is_empty()) else { return (Value::Null, Value::Null) };
    let (mut reacts, mut reactors) = (Map::new(), Map::new());
    for (sign, ids) in &look.reactions {
        reacts.insert(sign.clone(), json!(ids.len()));
        reactors.insert(sign.clone(), json!(ids.iter().map(|id| name_of(id)).collect::<Vec<_>>()));
    }
    (Value::Object(reacts), Value::Object(reactors))
}

/// The small word beside the time of a pinned message.
pub(super) fn note(look: Option<&Look>) -> Option<String> { look.filter(|l| l.pinned).map(|_| "pinned".to_owned()) }

impl Rooms {
    /// His press on the sign `sign` of the message `id`: it is set, or taken away when he had set it.
    pub(super) fn press(&self, at: &(Project, Room), me: &Caller, id: &str, sign: &str) -> (u16, Value) {
        let (project, room) = (&at.0.0, &at.1.id);
        // The bar is offered on an answer inside a thread too, and Op::Thread refuses an answer id
        // (rules/thread.rs wants adds.root to be none), so the row is read from the page itself.
        // The page asks for the one row at its own number, not the newest 200: a message older than
        // that window still has its bar pressed, and only an id that is not a number gets 404.
        let number = id.strip_prefix('e').and_then(|rest| rest.split_once('-')).and_then(|(n, _)| n.parse::<u64>().ok()).filter(|n| *n < u64::MAX);
        let Some(number) = number else { return err_json(404, "No such message in this room.") };
        let page = Op::Page {
            room: Some(room.clone()),
            feed: false,
            page: Page { limit: Some(1), from: Some(Turn { before: number + 1, head: number }) },
        };
        let (row, look) = match self.ask(project, me, page) {
            Ok(Reply::Said(Answer::Page(got))) => match got.rows.iter().find(|e| e.id == id) {
                Some(row) => (row.clone(), got.looks.get(&row.n).cloned()),
                None => return err_json(404, "No such message in this room."),
            },
            _ => return err_json(503, "The room did not answer."),
        };
        let (on, post) = if sign == PIN {
            if me.id != OWNER { return err_json(403, NOT_YOURS); }
            let on = !look.as_ref().is_some_and(|l| l.pinned);
            (on, Post::Pin { target: id.to_owned(), on, from: Speaker::default() })
        } else {
            let ids = look.as_ref().and_then(|l| l.reactions.get(sign));
            let on = !ids.is_some_and(|ids| ids.contains(&me.id));
            (on, Post::React { target: id.to_owned(), sign: sign.to_owned(), on, from: Speaker::default() })
        };
        let request_id = fleetd_infra::crypto::random_bytes::<16>()
            .map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap_or_else(|_| format!("press-{}", row.n));
        match self.post(project, me, Op::Post { room: room.clone(), request_id, post, mark: None }) {
            Ok(_) => (200, json!({"ok": true, "said": format!("{} {sign}.", if on { "Set" } else { "Took off" }), "room": room})),
            Err(refused) => refused,
        }
    }
}
