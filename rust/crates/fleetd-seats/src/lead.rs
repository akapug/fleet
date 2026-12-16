//! The seat paging order: the one seat a page about a seat goes to (gen3 fleetd/seats/ops.py `lead_for` over
//! `lead_candidates`, `_named_leads`, `_standing_in` and `_named_in`). The order is the seat's room project's lead, then the lead of
//! `proxywatch.outbox_lead_project`, then `seats.integrator_seat`; a project whose lead does not read is passed over. A
//! named lead that rests or is archived is never paged by that name: the page goes to the one live seat its rename
//! lineage or its rest (or archive) note names, followed at most two moves, else the next name in the order.
//!
//! gen3's Rust front (fleetd-bin cli_autoswitch.rs `lead_for_seat`) skipped the outbox project and its stand-in walk; this
//! follows the Python order. This is not a delivery check: a caller that cannot reach the seat named says so.

use crate::lifecycle::{self, RestReading};
use crate::record::{self, RosterView};
use serde_json::{Map, Value};
use std::path::Path;

/// gen3 `_STAND_IN_HOPS`: how many moves a page follows past the authored name.
const STAND_IN_HOPS: usize = 2;

/// gen3 `lead_candidates(home, record)` (ops.py 227-240): every name in the paging order, best first, each resolved
/// through [`standing_in`] BEFORE anyone chooses: a rested or archived lead is never a candidate by its own name, only
/// through the live seat its rename lineage or its rest (or archive) note names; a name nothing stands in for is passed
/// over. Deduplicated, so a lead that is also the integrator is one candidate. `setting` is the fleet settings fold
/// (None for a key it does not know); `chat_dir` holds the roster the stand-in walk reads (None: no stand-in is found,
/// so a resting lead is passed over). A caller with its own refusals (the seat itself, a seat it reads dead) takes the
/// first one that survives them.
pub fn candidates(global: &Path, chat_dir: Option<&Path>, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>, now: f64) -> Vec<String> {
    let text = |key: &str| setting(key).and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty());
    let room = record.get("room").and_then(Value::as_str).filter(|r| !r.is_empty());
    let room_project = room.and_then(|r| crate::duty::project_key_from_global(global, r).ok().flatten());
    let project_leads = [room_project, text("proxywatch.outbox_lead_project")]
        .into_iter()
        .flatten()
        .filter_map(|project| crate::duty::project_lead(global, &project).ok().flatten().filter(|lead| !lead.is_empty()));
    let roster = chat_dir.and_then(|dir| record::read_roster_view(dir, now as i64).ok());
    let mut out: Vec<String> = Vec::new();
    for name in project_leads.chain(text("seats.integrator_seat")) {
        if let Some(live) = standing_in(global, roster.as_ref(), &name, now) {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&live)) {
                out.push(live);
            }
        }
    }
    out
}

/// gen3 `lead_for(home, record)`: the first of [`candidates`], or None.
pub fn lead_for(global: &Path, chat_dir: Option<&Path>, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>, now: f64) -> Option<String> {
    candidates(global, chat_dir, record, setting, now).into_iter().next()
}

/// gen3 `_standing_in`: the seat a page for `name` reaches, or None when no live seat stands in. An unended rest
/// or a standing archive is no lead; an unreadable record is no proof the seat is gone, so the name stands.
fn standing_in(global: &Path, roster: Option<&RosterView>, name: &str, now: f64) -> Option<String> {
    let (mut seen, mut current) = (Vec::new(), name.to_owned());
    loop {
        let rest = match lifecycle::read_rest(global, &current) {
            RestReading::Read(Some(rec)) if !crate::wake::rest::over(&rec, now) => Some(rec),
            _ => None,
        };
        let filed = record::archive_read(global, &current).ok().flatten().filter(|rec| !record::archive_over(rec));
        let because = match (&rest, &filed) {
            (Some(rec), _) => Some(rec.because.clone()),
            (None, Some(rec)) => rec.get("because").and_then(Value::as_str).map(str::to_owned),
            (None, None) => return Some(current),
        };
        seen.push(current.to_lowercase());
        let roster = roster?;
        if seen.len() > STAND_IN_HOPS {
            return None;
        }
        let moved = record::renamed_to(global, &current, roster).ok().flatten().filter(|m| !seen.contains(&m.to_lowercase()));
        current = moved.or_else(|| named_in(because.as_deref().unwrap_or(""), roster, &seen))?;
    }
}

/// gen3 `_named_in`: the one roster seat `text` names as a whole word (`[A-Za-z0-9]([A-Za-z0-9_.-]*[A-Za-z0-9])?`), outside
/// `seen`; None for none or several.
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
