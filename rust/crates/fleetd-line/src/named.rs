
use crate::Join;
use fleetd_seats::record;
use std::collections::BTreeMap;
use std::path::Path;

/// Agents by their names here, each with the project it works for where that is another one than the line's.
pub type Agents = BTreeMap<String, Option<String>>;

/// The names of such a list; None where one is no agent's name, or there is none.
pub fn names(list: &str) -> Option<Vec<String>> {
    let names: Vec<String> = list.split(',').filter(|name| !name.is_empty()).map(str::to_owned).collect();
    (!names.is_empty() && names.iter().all(|name| fleetd_chat::names::is_seat_token(name))).then_some(names)
}

/// Whom this line offers now. None: our own roster does not read, and that sends nobody away.
pub fn offered(state_root: &Path, global: &Path, join: &Join) -> Option<Agents> {
    record::standing_seats_of(state_root, global, &join.project, &join.agents)
}

/// What the log, the command and the owner's page say of the names in a line's word; None where it names nobody.
pub fn said(state_root: &Path, global: &Path, join: &Join) -> Option<String> {
    if join.agents.is_empty() {
        return None;
    }
    let Some(seats) = offered(state_root, global, join) else { return Some(format!("of {} it is not known now whether they stand", join.agents.join(", "))) };
    let renamed = record::current_names(global);
    let is = |name: &str| seats.keys().any(|seat| seat.eq_ignore_ascii_case(name));
    let gone: Vec<&str> = join.agents.iter().map(String::as_str).filter(|name| !is(name) && !renamed.get(&name.to_lowercase()).is_some_and(|now| is(now))).collect();
    let others: Vec<String> = seats.iter().filter_map(|(seat, of)| Some((seat, of.as_deref()?))).map(|(seat, of)| if of.is_empty() { seat.clone() } else { format!("{seat} of {of}") }).collect();
    let others = if others.is_empty() { "no agent of another project can be called there".to_owned() } else { format!("agents of other projects that can be called there too: {}", others.join(", ")) };
    Some(if gone.is_empty() { others } else { format!("{others}; no agent of this name stands here: {}", gone.join(", ")) })
}
