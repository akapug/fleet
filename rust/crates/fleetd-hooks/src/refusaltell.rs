//! A guard that keeps refusing one seat is named to that seat, once an episode.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use fleetd_infra::friction::token;
use fleetd_infra::fs::read_regular;
use serde_json::{json, Map, Value};

use crate::facts::lane_stop::{refusals_by_guard, friction_tail_max_bytes};
use crate::friction::dial::{read_dial, DIAL_DEFAULT};

/// Guards whose refusals are not the seat's friction: a Stop hold is its own message and a re-stop passes.
pub(crate) const SKIP_KEY: &str = "friction.tell_skip_guards";
const SKIP_DEFAULT: &str = "stop-guard";
const DAY_S: f64 = 86_400.0;

/// One owed tell: the line, the guard it names, its leading check, and the entry that worded it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tell {
    pub line: String,
    pub guard: String,
    pub check: String,
    pub id: String,
}

fn told_path(global_dir: &Path, seat: &str) -> PathBuf {
    global_dir.join(".state").join("refusal-told").join(format!("{seat}.json"))
}

fn told(global_dir: &Path, seat: &str) -> Map<String, Value> {
    read_regular(&told_path(global_dir, seat))
        .ok()
        .and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(global_dir: &Path, seat: &str, doc: &Map<String, Value>) {
    let _ = crate::settle::atomic_write_no_sync(&told_path(global_dir, seat), Value::Object(doc.clone()).to_string().as_bytes(), 0o600);
}

fn is_skipped(settings: &BTreeMap<String, Value>, guard: &str, check: &str) -> bool {
    let matches = |entry: &str| {
        entry == guard
            || (!check.is_empty()
                && (entry == check || entry.strip_prefix(guard).and_then(|r| r.strip_prefix(':')) == Some(check)))
    };
    match settings.get(SKIP_KEY).and_then(Value::as_array) {
        Some(list) => list.iter().filter_map(Value::as_str).any(matches),
        None => matches(SKIP_DEFAULT),
    }
}

/// Effective count and busiest check for `guard` after dropping skipped entries.
/// `argv-guard` is the PreToolUse umbrella over unrelated rules (`hub-cost`, `credential-read`, `force-push`, ...),
/// so one single rule must reach the dial on its own instead of summing unrelated one-offs; single-purpose guards
/// (`identity`, `never-track`) sum their hook stages (`pre-commit`, `pre-merge-commit`).
fn guard_count(settings: &BTreeMap<String, Value>, guard: &str, checks: &BTreeMap<String, i64>) -> Option<(i64, String)> {
    if is_skipped(settings, guard, "") {
        return None;
    }
    let unskipped = || {
        checks
            .iter()
            .filter(|(check, &n)| n > 0 && !is_skipped(settings, guard, check))
    };
    let (top_check, &top_n) = unskipped().max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))?;
    if guard == "argv-guard" {
        Some((top_n, top_check.clone()))
    } else {
        let sum: i64 = unskipped().map(|(_, &n)| n).sum();
        Some((sum, top_check.clone()))
    }
}

/// Whether a late-carried tell is still owed under the seat's current latch file and live skip list.
pub(crate) fn still_owed(global_dir: &Path, settings: &BTreeMap<String, Value>, seat: &str, tell: &Tell) -> bool {
    token(seat)
        && !is_skipped(settings, &tell.guard, &tell.check)
        && !told(global_dir, seat).contains_key(&tell.guard)
}

/// What this prompt owes `seat`, or None. `steer` is the live `refused` entry's (id, line).
pub(crate) fn owed(
    global_dir: &Path,
    front_state: &Path,
    settings: &BTreeMap<String, Value>,
    prefix: &str,
    steer: (String, String),
    seat: &str,
    now: f64,
) -> Option<Tell> {
    if !token(seat) || !now.is_finite() || now <= 0.0 {
        return None;
    }
    let (_, authored) = fleetd_store::registry_bindings::registry_paths(front_state, global_dir);
    let dial = read_dial(&authored)["value"].as_i64().unwrap_or(DIAL_DEFAULT);
    let retain = settings.get("friction.retain_days").and_then(Value::as_i64).filter(|d| *d > 0).unwrap_or(29);
    let max = friction_tail_max_bytes(settings.get("friction.tail_max_bytes"));
    let counts = refusals_by_guard(global_dir, seat, prefix, now - DAY_S, now, retain, max).ok()?;
    let mut said = told(global_dir, seat);
    let before = said.len();
    said.retain(|guard, _| {
        counts
            .get(guard)
            .and_then(|c| guard_count(settings, guard, c))
            .is_some_and(|(n, _)| n >= dial)
    });
    if said.len() != before {
        save(global_dir, seat, &said);
    }
    let (guard, n, check) = counts
        .iter()
        .filter(|(guard, _)| !said.contains_key(*guard))
        .filter_map(|(guard, checks)| {
            let (n, check) = guard_count(settings, guard, checks)?;
            (n >= dial).then_some((guard, n, check))
        })
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))?;
    let subject = if !check.is_empty() && check != *guard {
        format!("{guard} (most often {check})")
    } else {
        guard.clone()
    };
    let (id, words) = steer;
    let line = words.replace("{subject}", &subject).replace("{count}", &n.to_string());
    Some(Tell { line, guard: guard.clone(), check, id })
}

/// The answer that named `guard` to `seat` has left: this episode is said.
pub(crate) fn delivered(global_dir: &Path, seat: &str, guard: &str, at: &str) {
    if !token(seat) {
        return;
    }
    let mut said = told(global_dir, seat);
    said.insert(guard.to_owned(), json!(at));
    save(global_dir, seat, &said);
}
