
use crate::lifecycle::{self, RestReading};
use crate::record::{self, RosterView};
use serde_json::{Map, Value};
use std::path::Path;

const STAND_IN_HOPS: usize = 2;

/// Each project's lead comes after the seat that stands in for it now ([`crate::standin`]): this is who is told. Who MAY do
/// what a lead may is [`authority`].
pub fn candidates(global: &Path, chat_dir: Option<&Path>, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>, now: f64) -> Vec<String> {
    order(global, chat_dir, record, setting, now, &|project, lead| {
        let first = crate::team::instead(global, project, lead.clone(), now);
        vec![first, lead]
    })
}

/// [`candidates`] without the seats that stand in for a lead: who may do what a lead may.
pub fn authority(global: &Path, chat_dir: Option<&Path>, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>, now: f64) -> Vec<String> {
    order(global, chat_dir, record, setting, now, &|_, lead| vec![lead])
}

fn order(global: &Path, chat_dir: Option<&Path>, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>, now: f64, of: &dyn Fn(&str, String) -> Vec<String>) -> Vec<String> {
    let text = |key: &str| setting(key).and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty());
    let room = record.get("room").and_then(Value::as_str).filter(|r| !r.is_empty());
    let room_project = room.and_then(|r| crate::duty::project_key_from_global(global, r).ok().flatten());
    const OUTBOX_LEAD_PROJECT: &str = "fleet";
    // Build the team policy lazily only when a registered project actually has an authored team to validate:
    // use the caller's setting fold when it supplies `project_state.team_roles`, else fall back to `<global>/settings.json`.
    let mut policy: Option<Result<crate::team::Policy, String>> = None;
    let project_leads: Vec<String> = [room_project, Some(OUTBOX_LEAD_PROJECT.to_owned())]
        .into_iter()
        .flatten()
        .filter_map(|project| {
            let lead = crate::team::lead_lazy(global, &project, || {
                policy
                    .get_or_insert_with(|| match setting("project_state.team_roles") {
                        Some(v) => crate::team::Policy::of(|k| (k == "project_state.team_roles").then(|| v.clone())),
                        None => crate::team::home_policy(global),
                    })
                    .clone()
            })
            .ok()
            .flatten()
            .filter(|lead| !lead.is_empty())?;
            Some(of(&project, lead))
        })
        .flatten()
        .collect();
    let roster = chat_dir.and_then(|dir| record::read_roster_view(dir, now as i64).ok());
    let mut out: Vec<String> = Vec::new();
    for name in project_leads.into_iter().chain(text("seats.integrator_seat")) {
        if let Some(live) = standing_in(global, roster.as_ref(), &name, now, false) {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&live)) {
                out.push(live);
            }
        }
    }
    out
}

pub fn lead_for(global: &Path, chat_dir: Option<&Path>, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>, now: f64) -> Option<String> {
    candidates(global, chat_dir, record, setting, now).into_iter().next()
}

/// The lead of `room`'s own project, or who stands in for it; None where the room names no project or its team no lead. For
/// what a person writes in a room: no other project's lead and no integrator is rung for it, as [`lead_for`] would.
pub fn room_lead(global: &Path, chat_dir: Option<&Path>, room: &str, now: f64) -> Option<String> {
    let project = crate::duty::project_key_from_global(global, room).ok().flatten()?;
    let lead = crate::duty::project_lead(global, &project).ok().flatten().filter(|lead| !lead.is_empty())?;
    let roster = chat_dir.and_then(|dir| record::read_roster_view(dir, now as i64).ok());
    [crate::team::instead(global, &project, lead.clone(), now), lead].iter().find_map(|name| standing_in(global, roster.as_ref(), name, now, false))
}

/// What takes `name` out of answering now: a word for it, and the note its record carries. An unreadable record is no proof
/// the seat is gone.
fn standing(global: &Path, name: &str, now: f64) -> Option<(&'static str, String)> {
    if let RestReading::Read(Some(rec)) = lifecycle::read_rest(global, name) {
        if !crate::wake::rest::over(&rec, now) && !crate::wake::rest::any_word(&rec) {
            return Some((if rec.kind.as_deref() == Some("wall") { "walled" } else { "resting" }, rec.because));
        }
    }
    let filed = record::archive_read(global, name).ok().flatten().filter(|rec| !record::archive_over(rec))?;
    Some(("archived", filed.get("because").and_then(Value::as_str).unwrap_or_default().to_owned()))
}

/// Why `name` cannot answer a page now: "resting", "walled", "archived", or "gone" from the chat roster. None: it can, or
/// no record that reads says otherwise.
pub fn away(global: &Path, chat_dir: &Path, name: &str, now: f64) -> Option<String> {
    let gone = || {
        let live = record::read_roster_view(chat_dir, now as i64).ok()?.live;
        (!live.is_empty() && !live.iter().any(|s| s.eq_ignore_ascii_case(name))).then_some("gone")
    };
    standing(global, name, now).map(|(word, _)| word).or_else(gone).map(str::to_owned)
}

/// `name` if it can answer now, else the live seat that stands in for it ([`standing_in`]): who a line for `name` is written to.
pub fn reached(global: &Path, chat_dir: Option<&Path>, name: &str, now: f64) -> Option<String> {
    let roster = chat_dir.and_then(|dir| record::read_roster_view(dir, now as i64).ok());
    standing_in(global, roster.as_ref(), name, now, true)
}

fn standing_in(global: &Path, roster: Option<&RosterView>, name: &str, now: f64, check_gone: bool) -> Option<String> {
    let (mut seen, mut current) = (Vec::new(), name.to_owned());
    loop {
        let gone = check_gone && roster.is_some_and(|r| !r.live.is_empty() && !r.live.iter().any(|s| s.eq_ignore_ascii_case(&current)));
        let because = match standing(global, &current, now) {
            Some((_, because)) => because,
            None if gone => String::new(),
            None => return Some(current),
        };
        seen.push(current.to_lowercase());
        let roster = roster?;
        if seen.len() > STAND_IN_HOPS {
            return None;
        }
        let moved = record::renamed_to(global, &current, roster).ok().flatten().filter(|m| !seen.contains(&m.to_lowercase()));
        current = moved.or_else(|| named_in(&because, roster, &seen))?;
    }
}

fn named_in(text: &str, roster: &RosterView, seen: &[String]) -> Option<String> {
    let words: Vec<String> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
        .map(|run| run.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let mut named = roster.live.iter().filter(|seat| words.contains(&seat.to_lowercase()) && !seen.contains(&seat.to_lowercase()));
    match (named.next(), named.next()) {
        (Some(one), None) => Some(one.clone()),
        _ => None,
    }
}
