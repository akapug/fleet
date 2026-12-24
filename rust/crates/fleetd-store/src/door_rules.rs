//! Which act-bound store rules something says at the act, and which stand bound and silent (`fleet store coverage`).
//!
//! A rule declares an act by a `route:act.*` keyword. The door says it when `door.rules` or the host's `door-rules`
//! list it, when it is bound to a sensor, or when it is the best-ranked gloss of a route the `meld-first` rule
//! reads.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use crate::store_model::{self, StoreEntry};
use crate::store_resolve;

const SENSOR: &str = "sensor.";
/// The routes rules/meld_first.ts reads through `store.gloss`, which answers each with its best-ranked gloss.
const MELD_FIRST: [&str; 4] = ["act.fleet.dm", "act.fleet.chat.dm", "act.fleet.chat.post", "act.fleet.dispatch.send"];

/// This host's own `door-rules` in `local-names.json`; a missing or unreadable file names none.
pub fn local_rules(global_dir: &Path) -> Vec<String> {
    let Ok(bytes) = fleetd_infra::fs::read_regular(&global_dir.join("local-names.json")) else { return Vec::new() };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return Vec::new() };
    let words = doc.get("door-rules").and_then(Value::as_array).into_iter().flatten();
    words.filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// Per route, the glossed entry `store.gloss` answers with: the highest confidence, then the newest. A sensor-bound entry
/// is none: its gloss is about a reading.
pub fn best_glosses<'a>(rows: impl IntoIterator<Item = &'a StoreEntry>) -> BTreeMap<String, &'a StoreEntry> {
    let mut best: BTreeMap<String, ((f64, f64), &StoreEntry)> = BTreeMap::new();
    for e in rows {
        if !store_resolve::jit_candidate(e) || e.gloss.trim().is_empty() {
            continue;
        }
        let declared = store_model::routes(&e.keywords);
        if declared.iter().any(|r| r.starts_with(SENSOR)) {
            continue;
        }
        let rank = (e.confidence, store_model::recency(if e.last_updated.is_empty() { &e.stated_ts } else { &e.last_updated }));
        for route in declared {
            if best.get(&route).is_none_or(|(held, _)| rank > *held) {
                best.insert(route, (rank, e));
            }
        }
    }
    best.into_iter().map(|(route, (_, e))| (route, e)).collect()
}

/// Whether any call can stand in `route` (rules/door_notes.ts): a fleet or fab call stands in `act.fleet.<verb>[.<word>]`
/// only, never in `act.cmd.fab.*` and never a third word deep.
fn can_match(route: &str) -> bool {
    match route.strip_prefix("act.fleet.") {
        Some(tail) => tail.split('.').count() <= 2,
        None => !["act.cmd.fab", "act.cmd.fleet"].iter().any(|p| route == *p || route.strip_prefix(p).is_some_and(|t| t.starts_with('.'))),
    }
}

/// An act-bound rule nothing says at its act.
pub struct Silent<'a> {
    pub entry: &'a StoreEntry,
    pub routes: Vec<String>,
    /// No call can ever stand in any of the routes, so listing the rule would not help.
    pub unmatchable: bool,
}

/// The act-bound rules among `rows` that nothing says at their act. `meld_first`: that rule is on.
pub fn silent<'a>(rows: &'a [StoreEntry], listed: &BTreeSet<String>, meld_first: bool, now: f64) -> Vec<Silent<'a>> {
    let glossed: BTreeSet<&str> = if meld_first {
        let best = best_glosses(rows);
        MELD_FIRST.iter().filter_map(|r| best.get(*r)).map(|e| e.id.as_str()).collect()
    } else {
        BTreeSet::new()
    };
    let mut out = Vec::new();
    for entry in rows.iter().filter(|e| store_resolve::jit_candidate(e) && !store_model::expired(e, now)) {
        let declared = store_model::routes(&entry.keywords);
        if declared.iter().any(|r| r.starts_with(SENSOR)) || glossed.contains(entry.id.as_str()) {
            continue;
        }
        let routes: Vec<String> = declared.into_iter().filter(|r| r.starts_with("act.")).collect();
        let unmatchable = !routes.iter().any(|r| can_match(r));
        if !routes.is_empty() && (unmatchable || !listed.contains(&entry.id)) {
            out.push(Silent { entry, routes, unmatchable });
        }
    }
    out
}
