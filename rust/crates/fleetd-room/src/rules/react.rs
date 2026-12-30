//! A sign under a message, and its place at the top.

use super::*;

const SIGN_MAX: usize = 64;

/// `post` is a sign or a pin for the message with number `target`.
pub(super) fn decide(rules: &Rules, role: Role, post: &Post, target: u64) -> Got<()> {
    match post {
        Post::React { sign, on, .. } => {
            let whole = !sign.is_empty() && sign.trim() == sign && sign.len() <= SIGN_MAX;
            check(whole, "a sign is 1 to 64 bytes without space around it")?;
            let look = rules.snap.looks.get(&target);
            let room =
                look.is_none_or(|l| l.reactions.contains_key(sign) || l.reactions.len() < LIST_MAX);
            check(!on || room, "a message has at most 50 different signs")
        }
        _ if role == Role::Guest => unseen(),
        _ => Ok(()),
    }
}

pub(super) fn fold(mut look: Look, entry: &Entry) -> Look {
    let on = entry.said.on == Some(true);
    let Some(sign) = entry
        .said
        .sign
        .clone()
        .filter(|_| entry.said.kind == Kind::React)
    else {
        return Look { pinned: on, ..look };
    };
    let mut who = look.reactions.remove(&sign).unwrap_or_default();
    who.retain(|id| *id != entry.actor.id);
    if on {
        who.push(entry.actor.id.clone());
    }
    if !who.is_empty() {
        look.reactions.insert(sign, who);
    }
    look
}
