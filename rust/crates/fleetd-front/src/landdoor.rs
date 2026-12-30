//! What the landing system holds of each lane's tip, for the finished lanes nobody handed in
//! (fleetd-tasks work/unhanded.rs): the log is read on from where the last look stopped.

use fleetd_land::kinds::Refusal;
use fleetd_land::log::Event;
use fleetd_tasks::work::unhanded::Door;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub(crate) struct Doors {
    folder: PathBuf,
}

impl Doors {
    pub(crate) fn new(global: &Path) -> Doors {
        Doors { folder: global.join(fleetd_land::lands::FOLDER) }
    }

    /// None where nothing lands by the door, or its log does not read.
    pub(crate) fn of(&self, repo: &Path) -> Option<BTreeMap<(String, String), Door>> {
        let url = fleetd_infra::routeread::project_identity(repo);
        // Where people keep main a lane that is up as a branch waits for them, and its author is asked for nothing more.
        let people: BTreeMap<_, _> = fleetd_gates::land::handed_tips(&self.folder, repo).into_iter().map(|lane| (lane, Door::Waits)).collect();
        let Some(path) = fleetd_land::lands::log_of(&self.folder, &url) else { return (!people.is_empty()).then_some(people) };
        let mut held = fleetd_land::heads::with_lifecycle(&path, false, held_of).map_err(|e| eprintln!("unhanded lanes: {}", e.0)).ok()?;
        held.extend(people);
        Some(held)
    }
}

fn held_of(rows: &[fleetd_land::log::Entry]) -> BTreeMap<(String, String), Door> {
    let (mut held, mut asked) = (BTreeMap::new(), HashMap::new());
    for row in rows {
        match &row.event {
            Event::Asked(c) => {
                let tip = c.tip.as_str().to_owned();
                asked.insert(c.id.0.clone(), tip.clone());
                held.insert((fleetd_land::desk::branch_of(&c.id).to_owned(), tip), Door::Waits);
            }
            Event::Refused { change, why, .. } => {
                if let Some(tip) = asked.get(&change.0) {
                    held.insert((fleetd_land::desk::branch_of(change).to_owned(), tip.clone()), Door::Refused(word(why)));
                }
            }
            _ => {}
        }
    }
    held
}

fn word(why: &Refusal) -> &'static str {
    match why {
        Refusal::Conflict { .. } => "a conflict then",
        Refusal::Red(_) => "a red check",
        Refusal::ReadFirst(_) => "read first owed",
        Refusal::NotAllowed(said) if said.starts_with(fleetd_land::words::REQUEST) => "its pull request",
        Refusal::NotAllowed(_) => "seat not allowed",
        Refusal::Hook(_) => "the push hook",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_land::log::Entry;
    use serde_json::json;

    fn asked(seq: u64, id: &str, tip: &str) -> Entry {
        serde_json::from_value(json!({
            "seq": seq, "at_ms": seq * 1000,
            "event": {"asked": {"id": id, "project": "p", "author": "s", "author_family": "x", "tip": tip, "base": "a".repeat(40), "asked_at_ms": seq * 1000}}
        })).unwrap()
    }

    fn refused(seq: u64, id: &str, why: serde_json::Value) -> Entry {
        serde_json::from_value(json!({
            "seq": seq, "at_ms": seq * 1000,
            "event": {"refused": {"change": id, "author": "s", "why": why}}
        })).unwrap()
    }

    // danger: reached-people: a re-entered lane (`lane/NAME~2`) waiting at the door is falsely reported as never handed in.
    #[test]
    fn reentered_lane_maps_under_its_branch_name_for_waits_and_refused() {
        let (t1, t2, t3, t4, t5) = ("1".repeat(40), "2".repeat(40), "3".repeat(40), "4".repeat(40), "5".repeat(40));
        let rows = vec![
            asked(1, "lane/retry", &t1),
            refused(2, "lane/retry", json!({"not_allowed": "no"})),
            asked(3, "lane/retry~2", &t2),
            asked(4, "lane/refused2", &t3),
            refused(5, "lane/refused2", json!({"not_allowed": "no"})),
            asked(6, "lane/refused2~2", &t4),
            refused(7, "lane/refused2~2", json!({"hook": "pre-push"})),
            asked(8, "lane/same-tip", &t5),
            refused(9, "lane/same-tip", json!({"not_allowed": "no"})),
            asked(10, "lane/same-tip~2", &t5),
        ];
        let held = held_of(&rows);
        assert_eq!(held.get(&("lane/retry".to_owned(), t2)), Some(&Door::Waits));
        assert_eq!(held.get(&("lane/refused2".to_owned(), t4)), Some(&Door::Refused("the push hook")));
        assert_eq!(held.get(&("lane/same-tip".to_owned(), t5)), Some(&Door::Waits));
    }
}
