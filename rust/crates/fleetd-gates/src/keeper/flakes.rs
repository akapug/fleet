//! Host-flake and contention observations in the keeper's existing record; no land attribution or automatic
//! reversion (gen3 `land/keeper_flakes.py`, ported with gen3 4e405cd69925: a red in a part that is green alone
//! files one thread per colliding module pair, never one per test per commit).
//!
//! TWO KINDS OF FLAKE, FILED APART (12-05, fleet-front-expert from ds41f's count): of 261 open loose threads on
//! flakes (rust/crates/fleetd-bones/src/threads.rs reads this record), 238 read "red, then green alone": a module
//! red in its part's run beside other modules and green when its job ran it again alone, filed once per test per
//! commit, so one contention event became dozens of threads and the 3 tests red alone at two or more commits
//! drowned. Now:
//!
//! - a CONTENTION event (red in the part, green alone: the judge's `flaky` minus host flakes) is kept here, keyed
//!   by the colliding modules ([`part_contention`]), never by test or commit; the loose-threads computer files one
//!   thread per key;
//! - a HOST flake (red alone on its raw host, whole on another: `events`) is a test's own thread at each commit once
//!   the test is red alone at `tasks.trunk_keeper.flake_thread_commits` distinct commits, which this record carries
//!   as `thread_commits` so its one reader uses the keeper's own setting; below that, it files under its module's
//!   contention thread.

use super::conf::Conf;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A contention thread's key prefix: the loose-threads computer's (rust/crates/fleetd-bones/src/threads.rs CONTENTION).
pub const CONTENTION: &str = "contention:";

/// A module row's `ran` span as gen3 `part_contention` reads it: a two-element list of numbers, or none.
fn ran(rows: &Map<String, Value>, module: &str) -> Option<(f64, f64)> {
    let span = rows.get(module)?.get("ran")?.as_array()?;
    if span.len() != 2 {
        return None;
    }
    let pair: Vec<f64> = span.iter().filter_map(Value::as_f64).collect();
    if pair.len() != 2 {
        return None;
    }
    Some((pair[0], pair[1]))
}

/// `[{key, module, tests, with, node}]` for one part's contention event: `flaky` the modules red in the part's run
/// and green when the job ran them again alone (module -> its red tests, sorted), `rows` the part's own record (the
/// keeper-result module rows; `ran` is each module's [from, to] in the body). `with` names the modules whose runs
/// overlapped this one's.
///
/// The key names the colliding modules: every module red in this part, plus the one module that ran beside all of
/// them when exactly one did (a pair named by the record); when the record cannot name it (several ran beside, or a
/// body that reports no `ran`), the key is the red module(s) alone, so the event still files under one thread across
/// tests and commits. 12-05: tests.parity.test_cli_run_native_watch_ops alone held 37 threads, one per commit it
/// went red in a part.
pub fn part_contention(flaky: &BTreeMap<String, Vec<String>>, rows: &Map<String, Value>, node: &str) -> Vec<Value> {
    let mut beside: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for module in flaky.keys() {
        let mine = ran(rows, module);
        let others: Vec<String> = rows
            .keys()
            .filter(|other| other.as_str() != module.as_str())
            .filter_map(|other| {
                let span = ran(rows, other)?;
                match mine {
                    Some((from, to)) if span.0 < to && from < span.1 => Some(other.clone()),
                    _ => None,
                }
            })
            .collect();
        let mut others = others;
        others.sort();
        beside.insert(module.clone(), others);
    }
    let mut common: BTreeSet<String> = BTreeSet::new();
    if !beside.is_empty() && beside.values().all(|v| !v.is_empty()) {
        let mut acc = beside.values().next().expect("non-empty").iter().cloned().collect::<BTreeSet<String>>();
        for v in beside.values().skip(1) {
            acc = acc.intersection(&v.iter().cloned().collect::<BTreeSet<String>>()).cloned().collect();
        }
        for module in flaky.keys() {
            acc.remove(module);
        }
        common = acc;
    }
    let mut named: BTreeSet<String> = flaky.keys().cloned().collect();
    if common.len() == 1 {
        named.insert(common.into_iter().next().expect("one common").clone());
    }
    let key = format!("{}{}", CONTENTION, named.into_iter().collect::<Vec<_>>().join("+"));
    flaky
        .iter()
        .map(|(module, tests)| {
            json!({"key": key, "module": module, "tests": tests, "with": beside.get(module).cloned().unwrap_or_default(), "node": node})
        })
        .collect()
}

/// `true` when two JSON values are equal the way gen3's `old.get(k) == event[k]` compares them.
fn same(a: Value, b: Value) -> bool {
    a == b
}

fn field(v: &Value, key: &str) -> Value {
    v.get(key).cloned().unwrap_or(Value::Null)
}

/// Keep one observation per pass/test/host pair inside the configured rolling window, and one per pass/contention
/// key/module ([`part_contention`]). Replays do not inflate counts.
pub fn remember(state: &mut Map<String, Value>, judged: &Value, conf: &Conf) {
    let now = judged.get("published_at").and_then(Value::as_f64).unwrap_or(0.0);
    let window = conf.flake_window_s;
    let kept = state.get("flakes").and_then(Value::as_object).cloned().unwrap_or_default();
    let kept_events: Vec<Value> = kept
        .get("events")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|e| {
                    e.get("at").and_then(Value::as_f64).is_some_and(|at| now - window <= at && at <= now)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut events = kept_events;
    for flake in judged.get("host_flakes").and_then(Value::as_array).into_iter().flatten() {
        let mut event = flake.clone();
        event["sha"] = field(judged, "sha");
        event["pass_at"] = field(judged, "at");
        event["at"] = field(judged, "published_at");
        event["log"] = field(judged, "log");
        let identity = ["sha", "pass_at", "test", "raw_host", "confirm_host"];
        if !events.iter().any(|old| identity.iter().all(|k| same(field(old, k), field(&event, k)))) {
            events.push(event);
        }
    }
    let mut contention: Vec<Value> = kept
        .get("contention")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|e| {
                    e.get("at").and_then(Value::as_f64).is_some_and(|at| now - window <= at && at <= now)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let alone: BTreeSet<String> = judged
        .get("host_flakes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|flake| flake.get("test").and_then(Value::as_str).map(str::to_owned))
        .collect();
    for part in judged.get("contention").and_then(Value::as_array).into_iter().flatten() {
        let tests: Vec<Value> = part
            .get("tests")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|t| !alone.contains(t.as_str().unwrap_or("")))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if tests.is_empty() {
            continue;
        }
        let owner = if conf.escalation_seat.is_empty() { Value::Null } else { json!(conf.escalation_seat) };
        let mut event = part.clone();
        event["tests"] = Value::Array(tests);
        event["sha"] = field(judged, "sha");
        event["pass_at"] = field(judged, "at");
        event["at"] = field(judged, "published_at");
        event["log"] = field(judged, "log");
        event["owner"] = owner;
        event["owner_basis"] = json!("the keeper's escalation seat: a contention event is its part's, not one test's");
        let identity = ["sha", "pass_at", "key", "module"];
        if !contention.iter().any(|old| identity.iter().all(|k| same(field(old, k), field(&event, k)))) {
            contention.push(event);
        }
    }
    if !events.is_empty() || !contention.is_empty() || state.contains_key("flakes") {
        state.insert(
            "flakes".into(),
            json!({"events": events, "contention": contention, "thread_commits": conf.flake_thread_commits}),
        );
    }
}