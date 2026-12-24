//! `judge.rungs` as a switch: one rung on or off, the others as they stand. `fleet seat toggle hook.<rung>` and the owner
//! door's toggle write what this answers through `Product::set_key`. Which names a door takes is the door's own check.
//! And which rung skips a landing lease may name.

use serde_json::{json, Value};

use super::catalog::Catalog;
use super::val;

pub const RUNGS_KEY: &str = "judge.rungs";

fn shipped(cat: &Catalog) -> Vec<&str> {
    cat.default_of(RUNGS_KEY).and_then(val::as_list).unwrap_or_default().iter().filter_map(val::Value::as_str).collect()
}

/// Whether the catalog's default list holds `member`.
pub fn is_shipped(cat: &Catalog, member: &str) -> bool { shipped(cat).contains(&member) }

/// Every rule id shipped in `rules/files.txt` (`<stem>.ts`, excluding `.d.ts`, `_` -> `-`).
pub fn shipped_rule_ids() -> Vec<String> {
    const FILES: &str = include_str!("../../../../../rules/files.txt");
    FILES
        .lines()
        .map(str::trim)
        .filter_map(|f| f.strip_suffix(".ts"))
        .filter(|stem| !stem.ends_with(".d") && !stem.is_empty())
        .map(|stem| stem.replace('_', "-"))
        .collect()
}

/// Whether `id` names a shipped rule file in `rules/files.txt`.
pub fn has_rule(id: &str) -> bool {
    shipped_rule_ids().iter().any(|r| r == id)
}

/// Every rung name in `words` that has no rule file in `rules/files.txt` (deduplicated, in order).
pub fn unknown_rungs<'a>(words: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let known = shipped_rule_ids();
    let mut missing = Vec::new();
    for word in words {
        if !known.iter().any(|r| r == word) && !missing.contains(&word) {
            missing.push(word);
        }
    }
    missing
}

pub fn rungs_after(cat: &Catalog, current: &Value, member: &str, on: bool) -> Result<Value, String> {
    let shipped = shipped(cat);
    let later = shipped.iter().position(|d| *d == member).map_or(&[][..], |at| &shipped[at + 1..]);
    let mut words: Vec<&str> = current.as_array().and_then(|a| a.iter().map(Value::as_str).collect::<Option<_>>()).ok_or("hook list is not a list of rung names")?;
    if !on {
        words.retain(|w| *w != member);
    } else if !words.contains(&member) {
        let at = words.iter().position(|w| later.contains(w)).unwrap_or(words.len());
        words.insert(at, member);
    }
    Ok(json!(words))
}

/// Every switch a `land.bnw_lease`'s `skips=` may name, the one list its readers share: friction record (fleetd-hooks friction_record.rs), `fleet land lease` (fleetd-gates land_lease.rs), scripts/land's bnw_lease_live and the land.bnw_lease doc.
pub const LEASE_SKIPS: [&str; 16] = ["FAB_HOSTPATH_SKIP", "FAB_SECRET_SKIP", "FAB_CONFLICT_MARKER_SKIP", "FAB_NEVER_TRACK_SKIP",
    "FAB_IDENTITY_SKIP", "FLEET_REVERT_TREE_OVERRIDE", "FAB_PRIVATE_NAME_CHANGE_SKIP", "FAB_EDIT_CHECKS_SKIP",
    "FAB_LANE_DISCIPLINE_SKIP", "FAB_INFLIGHT_GATE_SKIP", "FAB_PRIVATE_NAME_SKIP", "FAB_SEAM_DECLARE_SKIP",
    "FAB_RUNNER_MANIFEST_SKIP", "FAB_CHANGE_NOTE_SKIP", "FAB_HELP_COMPANION_SKIP", "FAB_TRAILER_SKIP"];
