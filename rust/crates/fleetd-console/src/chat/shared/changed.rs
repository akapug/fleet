//! A message that was edited or taken away, as its [`Look`] has it now.

use super::*;

/// What a row says now; none for one that says nothing to a reader.
pub(super) fn words(e: &Entry, look: Option<&Look>) -> Option<String> {
    if !matches!(e.said.kind, Kind::Message | Kind::Card | Kind::Answer | Kind::Work | Kind::Other(_)) { return None; }
    if let Some(l) = look.filter(|l| l.deleted_by.is_some()) {
        // A message that was taken away stands with no words of its own, and only when answers stand under it.
        return l.replies.as_ref().filter(|r| r.count > 0).map(|_| String::new());
    }
    let body = look.and_then(|l| l.body.as_ref()).or(e.said.body.as_ref()).map_or("", |b| b.trim());
    let choice = e.said.choice.as_ref().filter(|_| e.said.kind == Kind::Answer).map(|c| format!("answered: {c}\n"));
    Some(format!("{}{body}", choice.unwrap_or_default()).trim_end().to_owned()).filter(|said| !said.is_empty())
}

/// An agent's answer to a message that got other words since says so: they were never put to it, or it has not answered them.
pub(super) fn before(e: &Entry, answers: Option<&Look>) -> Option<String> {
    let changed = answers.and_then(|look| look.edited_at).is_some_and(|at| e.at < at);
    (changed && e.actor.sort == ActorSort::Agent && e.said.kind == Kind::Message).then(|| "answered before the change".to_owned())
}

/// The small word beside its time: "edited" when the message was changed, "deleted" when it was taken away.
pub(super) fn note(look: Option<&Look>) -> Option<String> {
    Some(match look? {
        l if l.deleted_by.is_some() => "deleted",
        l if l.edited_at.is_some() => "edited",
        _ => return None,
    }.to_owned())
}
