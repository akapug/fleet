//! What the landing system holds of each lane's tip, for the finished lanes nobody handed in
//! (fleetd-tasks work/unhanded.rs): the log is read on from where the last look stopped.

use fleetd_infra::heap::Reading;
use fleetd_land::kinds::Refusal;
use fleetd_land::log::{Event, Lifecycle};
use fleetd_tasks::work::unhanded::Door;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

pub(crate) struct Doors {
    folder: PathBuf,
}

type Logs = Mutex<HashMap<PathBuf, Lifecycle>>;

/// One follower a landing log, for the process: a second look reads only what was appended.
fn logs() -> &'static Logs {
    static LOGS: OnceLock<Arc<Logs>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Arc::new(Logs::default());
        let kept = Arc::downgrade(&logs);
        fleetd_infra::heap::register(move || {
            let logs = kept.upgrade()?;
            Some(vec![Reading::new("front.landdoor.logs", "landdoor.rs:LOGS", "the landing logs of the checkouts a lease names")
                .read(&logs, |r, l| r.entries(l.len()))])
        });
        logs
    })
}

impl Doors {
    pub(crate) fn new(global: &Path) -> Doors {
        Doors { folder: global.join(fleetd_land::lands::FOLDER) }
    }

    /// None where nothing lands by the door, or its log does not read.
    pub(crate) fn of(&self, repo: &Path) -> Option<BTreeMap<(String, String), Door>> {
        let url = fleetd_infra::routeread::project_identity(repo);
        let path = fleetd_land::lands::log_of(&self.folder, &url)?;
        let mut logs = logs().lock().unwrap_or_else(PoisonError::into_inner);
        let rows = logs.entry(path.clone()).or_default().read(&path, false).map_err(|e| eprintln!("unhanded lanes: {}", e.0)).ok()?;
        Some(held_of(rows))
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
