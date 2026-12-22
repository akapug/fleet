
use super::conf::Conf;
use super::parts::{node_throughput, Speeds, Walls};
use crate::land::git::{self, is_oid, short};
use crate::land::lander::{self, repo_state_dir, train_root};
use fleetd_infra::routeread::project_of;
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const SPELLING: &str = "fab ci trunk";
pub(crate) const STATE: &str = ".state/trunk-keeper.json";
/// The record key a judging pass's end stamps, whatever its verdict (pass.rs `end_pass`): the wall clock the keeper
/// last FINISHED a pass at. The resident `trunk-keeper-overdue` incident reads it (fleetd-front residentpasses.rs
/// `keeper_last_finish`).
pub(crate) const FINISHED_AT: &str = "finished_at";
pub(crate) const LEGACY_STATE: &str = ".state/trunk-keeper.early.json";
pub(crate) const LOGS: &str = ".state/trunk-keeper";
pub(crate) const VERDICTS: &str = ".state/trunk-keeper.verdicts.jsonl";
/// The FLAKED rows the loose-threads computer reads (fleetd-bones threads.rs, beside [`STATE`]): a red that passed on a rerun at the same sha.
pub(crate) const FLAKES: &str = ".state/flakes.jsonl";
pub(crate) const LOCK: &str = ".state/trunk-keeper.lock";
pub(crate) const ATTRIBUTE_LOCK: &str = ".state/trunk-keeper.attribute.lock";
pub(crate) const INCREMENTAL_LOCK: &str = ".state/trunk-keeper.incremental.lock";
pub(crate) const RECORD_LOCK: &str = ".state/trunk-keeper.record.lock";
pub(crate) const WALLS: &str = ".state/trunk-keeper.walls.json";
pub(crate) const CORES: &str = ".state/trunk-keeper.cores.json";
pub(crate) const THROUGHPUT: &str = ".state/trunk-keeper.throughput.json";
pub(crate) const ATTRIBUTE_RUN: &str = ".state/trunk-keeper.attribute-run.json";
pub(crate) const LEDGER: &str = ".state/landfast/lands.jsonl";
pub(crate) const LAND_RUNS: &str = ".state/landfast/land_runs.jsonl";
pub(crate) const REVERT_MEMORY: &str = ".state/landfast/revert-memory.json";
pub(crate) const BY: &str = "trunk-keeper";
/// The bound on the keeper's cheap local git reads that belong to no judged pass (rev-parse --show-toplevel,
/// remote get-url --push): both answer from the checkout's own metadata, so 30 s is far past any real read and far
/// under the pass's tasks.trunk_keeper.git_timeout_s law. An invariant of the read's shape, not a knob.
pub(crate) const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// The keeper record lock's wait bound: record mutations are quick, so a holder still running at 30 s is stuck, and
/// the waiter reports the lock error rather than stall the pass behind it.
const RECORD_LOCK_WAIT: Duration = Duration::from_secs(30);
/// The record lock's poll interval: far under RECORD_LOCK_WAIT, so a waiter notices release promptly without spinning.
const RECORD_LOCK_POLL: Duration = Duration::from_millis(20);
pub(crate) const TRIED: &str = "incremental_tried";
pub(crate) const ABANDONED: &str = "abandoned_passes";
pub(crate) const HISTORY: &str = "whole_green";
pub(crate) const RELEASE_HISTORY: &str = "release_history";
pub(crate) const OPEN: &str = "OPEN";
pub(crate) const FIXED: &str = "FIXED";
pub(crate) const REVERTED: &str = "REVERTED";
pub(crate) const NO_CURE: &str = "NO_CURE";
pub(crate) const CONFLICT: &str = "CONFLICT";
pub(crate) const GONE: &str = "GONE";
pub(crate) const OVERRIDDEN: &str = "OVERRIDDEN";
pub(crate) const REVERT_ACTUATOR: &str = "keeper-revert";
pub(crate) const REVERT_NOUN: &str = "trunk-land";
pub(crate) const ACT: &str = "act_and_notify";
pub(crate) const PROPOSE: &str = "propose";
pub(crate) const FAILED_LOAD: &str = "unittest.loader._FailedTest.";
pub(crate) const CANCEL_GRACE_S: i64 = 90;
pub(crate) const RC_OK: i32 = 0;
pub(crate) const RC_RED: i32 = 1;
pub(crate) const RC_USAGE: i32 = 2;
pub(crate) const RC_UNKNOWN: i32 = 3;

const OWN: [&str; 13] = [
    "judged",
    "baseline",
    "running",
    "last_run_at",
    "converge",
    "catches",
    "blockers",
    "flakes",
    "incremental_tried",
    "whole_green",
    "release_history",
    "abandoned_passes",
    FINISHED_AT,
];
const JUDGE_OWN: [&str; 4] = ["running", "last_run_at", "blockers", "abandoned_passes"];
const ATTRIBUTION_OWN: [&str; 2] = ["converge", "catches"];
const GREEN_KEYS: [&str; 13] = [
    "sha",
    "tree",
    "by",
    "at",
    "published_at",
    "whole",
    "suite",
    "green",
    "modules",
    "red",
    "unread",
    "new",
    "main_order",
];
const RELEASE_KEYS: [&str; 22] = [
    "sha",
    "tree",
    "by",
    "at",
    "published_at",
    "whole",
    "suite",
    "green",
    "modules",
    "red",
    "unread",
    "new",
    "main_order",
    "red_items",
    "module_nodes",
    "confirm_nodes",
    "node_load",
    "incremental",
    "red_run",
    "module_red",
    "module_red_ids",
    "host_issues",
];
const ABANDONED_KEPT: usize = 10;
const HISTORY_KEPT: usize = 20;
const SLOW_FACTOR: f64 = 0.7;

/// Resolved checkout, project name, and state directory for one keeper call (`place`).
#[derive(Clone, Debug)]
pub(crate) struct Placed {
    pub top: PathBuf,
    pub project: String,
    pub state_dir: PathBuf,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn runs_words(judged: &Map<String, Value>) -> String {
    judged
        .get("runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|r| {
            let w = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("?");
            let cached = if r.get("cached").and_then(Value::as_bool) == Some(true) { ", cached" } else { "" };
            let err = r.get("error").and_then(Value::as_str).map(|e| format!(" (error: {e})")).unwrap_or_default();
            format!("{} job {} on {}{cached}{err}", w("role"), w("job"), w("node"))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub(crate) fn place(
    repo_arg: Option<&str>,
    home_repo: bool,
    state_dir_arg: Option<&str>,
    fleet_home: &Path,
    fab_home: &Path,
    release_root: Option<&Path>,
    cwd: &Path,
) -> Result<Placed, String> {
    let here = if home_repo {
        match release_root {
            Some(rel) => super::escalation::keeper_repo(fleet_home, rel),
            None => cwd.to_path_buf(),
        }
    } else if let Some(r) = repo_arg {
        PathBuf::from(r)
    } else {
        cwd.to_path_buf()
    };
    let ran = git::run(&here, &["rev-parse", "--show-toplevel"], LOCAL_GIT_TIMEOUT, &[]);
    let top_str = git::py_strip(&ran.out);
    if !ran.ok() || top_str.is_empty() {
        return Err(format!("{} is no git checkout: run it in the project's checkout, or name --repo", here.display()));
    }
    let top = PathBuf::from(top_str);
    let registry = fleet_home.join("_global").join("registry.json");
    let Some(project) = project_of(&top, &registry)? else {
        return Err(format!("{} is no registered project's checkout", top.display()));
    };
    let state_dir = match state_dir_arg {
        Some(dir) => PathBuf::from(dir),
        None => keeper_state_dir(fab_home, fleet_home, &top),
    };
    Ok(Placed { top, project, state_dir })
}

/// The directory the trunk keeper's record lives in, for the checkout at `top`: `<fab home>/<keyed project>`, its
/// `.state/trunk-keeper.json` beside `landfast/` (the same `repo_state_dir` the land records under). One resolver for
/// the keeper that writes it and every reader (fleetd-bones threads' flakes source reads `<this>/.state/trunk-keeper.json`
/// and the `flakes.jsonl` beside it).
pub fn keeper_state_dir(fab_home: &Path, fleet_home: &Path, top: &Path) -> PathBuf {
    repo_state_dir(fab_home, &train_root(top, fleet_home))
}

/// The trunk keeper's record for the checkout at `top` (`.state/trunk-keeper.json`, [`STATE`]): the file `place` writes
/// and `load` reads, named once for the front's threads source too.
pub fn keeper_record(fab_home: &Path, fleet_home: &Path, top: &Path) -> PathBuf {
    keeper_state_dir(fab_home, fleet_home, top).join(STATE)
}

/// Read one JSON object record, failing closed on corruption and returning `absent` only on `NotFound`.
pub(crate) fn read_json_object(path: &Path, what: &str) -> Result<Map<String, Value>, String> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{what} ({}) does not read: {e}", path.display())),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{what} ({}) is not valid JSON: {e}", path.display()))?;
    doc.as_object().cloned().ok_or_else(|| format!("{what} is not an object"))
}

pub(crate) fn write_json_atomic(path: &Path, doc: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let text = dumps_value(doc, None, true);
    replace_atomic(path, text.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("writing {}: {e}", path.display()))
}

pub(crate) fn load(state_dir: &Path) -> Result<Map<String, Value>, String> {
    let mut state = read_json_object(&state_dir.join(STATE), "the keeper state")?;
    if let Some(j) = state.get("judged") {
        if !j.is_null() && !j.is_object() {
            return Err("the keeper's judged record is not an object".into());
        }
    }
    let undelivered: BTreeSet<String> = state
        .get("judged")
        .and_then(Value::as_object)
        .and_then(|j| j.get("attribution"))
        .and_then(Value::as_object)
        .filter(|a| a.get("state").and_then(Value::as_str) == Some("UNDELIVERED"))
        .and_then(|a| a.get("culprits"))
        .and_then(Value::as_object)
        .map(|m| m.values().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    if !undelivered.is_empty() {
        if let Some(eps) = state
            .get_mut("converge")
            .and_then(Value::as_object_mut)
            .and_then(|c| c.get_mut("episodes"))
            .and_then(Value::as_array_mut)
        {
            for ep in eps {
                if let Some(obj) = ep.as_object_mut() {
                    let is_open = obj.get("state").and_then(Value::as_str) == Some(OPEN);
                    let is_hit = obj.get("culprit").and_then(Value::as_str).is_some_and(|c| undelivered.contains(c));
                    if is_open && is_hit {
                        obj.insert("delivery_pending".into(), Value::Bool(true));
                    }
                }
            }
        }
    }
    Ok(state)
}

pub(crate) fn save_state(state_dir: &Path, state: &mut Map<String, Value>) -> Result<(), String> {
    let extra_keys: Vec<String> = state.keys().filter(|k| !OWN.contains(&k.as_str())).cloned().collect();
    if !extra_keys.is_empty() {
        let mut old = Map::new();
        for k in extra_keys {
            if let Some(v) = state.remove(&k) {
                old.insert(k, v);
            }
        }
        let aside = state_dir.join(LEGACY_STATE);
        if !aside.exists() {
            write_json_atomic(&aside, &Value::Object(old))?;
        }
    }
    write_json_atomic(&state_dir.join(STATE), &Value::Object(state.clone()))
}

pub(crate) fn with_record_lock<T>(state_dir: &Path, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let path = state_dir.join(RECORD_LOCK);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let _guard = LockGuard::exclusive_until(&path, Instant::now() + RECORD_LOCK_WAIT, RECORD_LOCK_POLL)
        .map_err(|e| format!("acquiring {}: {e}", path.display()))?;
    f()
}

pub(crate) fn same_verdict(a: Option<&Map<String, Value>>, b: Option<&Map<String, Value>>) -> bool {
    let (Some(a), Some(b)) = (a, b) else { return false };
    let sha_a = a.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty());
    sha_a.is_some() && sha_a == b.get("sha").and_then(Value::as_str) && a.get("at") == b.get("at")
}

pub(crate) fn write_judging(state_dir: &Path, state: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    with_record_lock(state_dir, || {
        let mut fresh = load(state_dir)?;
        for key in JUDGE_OWN {
            if let Some(v) = state.get(key) {
                fresh.insert(key.into(), v.clone());
            } else {
                fresh.remove(key);
            }
        }
        save_state(state_dir, &mut fresh)?;
        Ok(fresh)
    })
}

/// Record a quiet-main liveness heartbeat (`judged.checked_at = now`) when a keeper pass confirms main has not moved
/// past `tip`, leaving `published_at` and `at` untouched.
pub(crate) fn write_checked_at(state_dir: &Path, tip: &str, now: f64) -> Result<Map<String, Value>, String> {
    if !now.is_finite() || now <= 0.0 {
        return load(state_dir);
    }
    with_record_lock(state_dir, || {
        let mut fresh = load(state_dir)?;
        let matches = fresh
            .get("judged")
            .and_then(Value::as_object)
            .and_then(|j| j.get("sha"))
            .and_then(Value::as_str)
            == Some(tip);
        if matches {
            if let Some(j) = fresh.get_mut("judged").and_then(Value::as_object_mut) {
                j.insert("checked_at".into(), json!(now));
            }
            save_state(state_dir, &mut fresh)?;
        }
        Ok(fresh)
    })
}

pub(crate) fn superseded(state_dir: &Path, state: &Map<String, Value>, held: Option<&Map<String, Value>>) -> Result<Option<String>, String> {
    let owned;
    let held = match held {
        Some(h) => h,
        None => {
            owned = load(state_dir)?;
            &owned
        }
    };
    let mine = state.get("judged").and_then(Value::as_object);
    let now_j = held.get("judged").and_then(Value::as_object);
    if same_verdict(mine, now_j) {
        return Ok(None);
    }
    let sorted_new = |m: Option<&Map<String, Value>>| -> Vec<String> {
        let mut v: Vec<String> = m
            .and_then(|j| j.get("new"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        v.sort();
        v
    };
    let base_sha = |s: &Map<String, Value>| -> Option<String> {
        s.get("baseline").and_then(Value::as_object).and_then(|b| b.get("sha")).and_then(Value::as_str).map(str::to_owned)
    };
    if sorted_new(mine) == sorted_new(now_j) && base_sha(state) == base_sha(held) {
        return Ok(None);
    }
    let sha = now_j.and_then(|j| j.get("sha")).and_then(Value::as_str).unwrap_or("?");
    Ok(Some(format!("superseded by the verdict on main {}", short(sha))))
}

pub(crate) fn write_reply<F>(state_dir: &Path, apply: F) -> Result<(Vec<String>, Map<String, Value>), String>
where
    F: FnOnce(&mut Map<String, Value>) -> Result<(Vec<String>, bool), String>,
{
    with_record_lock(state_dir, || {
        let mut fresh = load(state_dir)?;
        let (lines, changed) = apply(&mut fresh)?;
        if changed {
            save_state(state_dir, &mut fresh)?;
        }
        Ok((lines, fresh))
    })
}

pub(crate) fn same_episode(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    let a_null = a.get("culprit").is_none_or(Value::is_null);
    let b_null = b.get("culprit").is_none_or(Value::is_null);
    if a_null && b_null {
        let ak = a.get("claim_key").and_then(Value::as_str).filter(|s| !s.is_empty());
        return ak.is_some() && ak == b.get("claim_key").and_then(Value::as_str);
    }
    a.get("culprit") == b.get("culprit") && a.get("judged") == b.get("judged")
}

pub(crate) fn fold_replies(state: &mut Map<String, Value>, fresh: &Map<String, Value>) -> usize {
    let Some(theirs) = fresh.get("converge").and_then(Value::as_object) else {
        return 0;
    };
    let mut folded = 0usize;
    let has_curing = |obj: &Map<String, Value>| {
        obj.get("curing").is_some_and(|v| !v.is_null() && v != &Value::Bool(false) && v.as_object().is_none_or(|m| !m.is_empty()))
    };
    let has_revert_intent = |obj: &Map<String, Value>| {
        obj.get("revert_intent")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false) && v.as_object().is_none_or(|m| !m.is_empty()))
    };
    let finite_num = |v: Option<&Value>| v.filter(|x| !x.is_boolean()).and_then(Value::as_f64).filter(|n| n.is_finite());
    for replied in theirs.get("episodes").and_then(Value::as_array).into_iter().flatten() {
        let Some(rep) = replied.as_object() else { continue };
        let Some(rep_curing) = rep.get("curing").filter(|v| v.is_object()) else { continue };
        let conv = state.entry("converge").or_insert_with(|| json!({}));
        if !conv.is_object() {
            *conv = json!({});
        }
        let eps = conv.as_object_mut().expect("object").entry("episodes").or_insert_with(|| json!([]));
        if !eps.is_array() {
            *eps = json!([]);
        }
        let book = eps.as_array_mut().expect("array");
        let Some(own) = book.iter_mut().filter_map(Value::as_object_mut).find(|e| same_episode(e, rep)) else {
            continue;
        };
        if has_curing(own) {
            continue;
        }
        own.insert("curing".into(), rep_curing.clone());
        if let (Some(rep_d), Some(own_d)) = (finite_num(rep.get("deadline")), finite_num(own.get("deadline"))) {
            own.insert("deadline".into(), json!(own_d.max(rep_d)));
        }
        if rep.get("state").and_then(Value::as_str) != Some(OPEN)
            && own.get("state").and_then(Value::as_str) == Some(OPEN)
            && !has_revert_intent(own)
        {
            for k in ["state", "fixed_on", "closed_at", "why"] {
                if let Some(v) = rep.get(k) {
                    own.insert(k.into(), v.clone());
                }
            }
        }
        folded += 1;
    }
    let sorted_tests = |obj: &Map<String, Value>| -> Vec<String> {
        let mut t: Vec<String> = obj
            .get("tests")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        t.sort();
        t
    };
    for replied in theirs.get("unattributed_cures").and_then(Value::as_array).into_iter().flatten() {
        let Some(rep) = replied.as_object() else { continue };
        let Some(rep_curing) = rep.get("curing").and_then(Value::as_object) else { continue };
        let conv = state.entry("converge").or_insert_with(|| json!({}));
        if !conv.is_object() {
            *conv = json!({});
        }
        let book_v = conv.as_object_mut().expect("object").entry("unattributed_cures").or_insert_with(|| json!([]));
        if !book_v.is_array() {
            *book_v = json!([]);
        }
        let book = book_v.as_array_mut().expect("array");
        let mark = (sorted_tests(rep), rep_curing.get("sha").cloned());
        let present = book.iter().filter_map(Value::as_object).any(|c| {
            let c_sha = c.get("curing").and_then(Value::as_object).and_then(|o| o.get("sha")).cloned();
            (sorted_tests(c), c_sha) == mark
        });
        if !present {
            book.push(Value::Object(rep.clone()));
            folded += 1;
        }
    }
    folded
}

pub(crate) fn write_attribution(state_dir: &Path, state: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    with_record_lock(state_dir, || {
        let mut fresh = load(state_dir)?;
        let mut merged = state.clone();
        fold_replies(&mut merged, &fresh);
        for key in ATTRIBUTION_OWN {
            if let Some(v) = merged.get(key) {
                fresh.insert(key.into(), v.clone());
            } else {
                fresh.remove(key);
            }
        }
        let owed = state.get("judged").and_then(Value::as_object).and_then(|j| j.get("attribution"));
        if fresh.get("judged").and_then(Value::as_object).is_some() && owed.is_some() && superseded(state_dir, state, Some(&fresh))?.is_none() {
            let mut next = owed.cloned().expect("checked");
            if let (Some(owed_obj), Some(page_obj)) = (
                next.as_object_mut(),
                fresh.get("judged").and_then(Value::as_object).and_then(|j| j.get("attribution")).and_then(Value::as_object),
            ) {
                if page_obj.get("page_routed").and_then(Value::as_bool) == Some(true) {
                    for k in ["page_routed", "page_at", "page_tests", "page_refusal"] {
                        if let Some(v) = page_obj.get(k) {
                            owed_obj.insert(k.into(), v.clone());
                        }
                    }
                }
            }
            if let Some(j) = fresh.get_mut("judged").and_then(Value::as_object_mut) {
                j.insert("attribution".into(), next);
            }
        }
        save_state(state_dir, &mut fresh)?;
        Ok(fresh)
    })
}

pub(crate) fn abandon_pass(state: &mut Map<String, Value>, why: &str, now: f64, by: Option<&str>) -> Option<Value> {
    let running = state.remove("running")?;
    let obj = running.as_object()?;
    let row = json!({
        "sha": obj.get("sha").cloned().unwrap_or(Value::Null),
        "at": obj.get("at").cloned().unwrap_or(Value::Null),
        "log": obj.get("log").cloned().unwrap_or(Value::Null),
        "why": why,
        "abandoned_at": now,
        "by": by.filter(|s| !s.is_empty()).unwrap_or(BY),
    });
    let mut list: Vec<Value> = state.get(ABANDONED).and_then(Value::as_array).cloned().unwrap_or_default();
    list.push(row.clone());
    if list.len() > ABANDONED_KEPT {
        let drop = list.len() - ABANDONED_KEPT;
        list.drain(..drop);
    }
    state.insert(ABANDONED.into(), Value::Array(list));
    Some(row)
}

// --------------------------------------------------------------------------- mainstate contract

pub(crate) fn timestamp(v: Option<&Value>) -> Option<f64> {
    v.filter(|x| !x.is_boolean()).and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0)
}

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn unique_names(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().filter(|s| !s.is_empty())?;
        if !seen.insert(s) {
            return None;
        }
        out.push(s.to_owned());
    }
    Some(out)
}

pub(crate) fn verdict_id(judged: &Map<String, Value>) -> Option<String> {
    let sha = judged.get("sha").and_then(Value::as_str).filter(|s| is_sha40(s))?;
    let pub_at = judged.get("published_at").filter(|v| timestamp(Some(v)).is_some())?;
    Some(format!("{sha}@{pub_at}"))
}

pub(crate) fn incremental_valid(proof: &Value) -> bool {
    let Some(p) = proof.as_object() else { return false };
    let (Some(prior), Some(rerun), Some(cleared), Some(recovered), Some(lands)) = (
        p.get("prior").and_then(Value::as_object),
        p.get("rerun").and_then(Value::as_object),
        p.get("cleared").and_then(Value::as_object),
        p.get("recovered").and_then(Value::as_object),
        p.get("lands").and_then(Value::as_array),
    ) else {
        return false;
    };
    if lands.is_empty() {
        return false;
    }
    let (Some(prior_sha), Some(prior_red), Some(rerun_mods), Some(cleared_mods), Some(cleared_red), Some(rec_mods), Some(rec_lands)) = (
        prior.get("sha").and_then(Value::as_str).filter(|s| is_sha40(s)),
        unique_names(prior.get("red")),
        unique_names(rerun.get("modules")).filter(|v| !v.is_empty()),
        unique_names(cleared.get("modules")),
        unique_names(cleared.get("red")),
        unique_names(recovered.get("modules")),
        unique_names(recovered.get("lands")),
    ) else {
        return false;
    };
    let _ = prior_sha;
    if timestamp(prior.get("at")).is_none()
        || timestamp(rerun.get("at")).is_none()
        || rerun.get("log").and_then(Value::as_str).is_none_or(str::is_empty)
    {
        return false;
    }
    let prior_set: BTreeSet<_> = prior_red.iter().collect();
    let cleared_red_set: BTreeSet<_> = cleared_red.iter().collect();
    let rerun_set: BTreeSet<_> = rerun_mods.iter().collect();
    let union_set: BTreeSet<_> = cleared_mods.iter().chain(rec_mods.iter()).collect();
    if prior_set != cleared_red_set || rerun_set != union_set {
        return false;
    }
    let (mut tips, mut rec_tips, mut rec_seen) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for row in lands {
        let Some(r) = row.as_object() else { return false };
        let Some(sha) = r.get("sha").and_then(Value::as_str).filter(|s| is_sha40(s)) else { return false };
        if !tips.insert(sha.to_owned()) {
            return false;
        }
        let said = r.get("said").and_then(Value::as_str);
        if !matches!(said, Some("PASS" | "NO NEW RED")) {
            return false;
        }
        match r.get("selection").and_then(Value::as_str) {
            Some("own") => {}
            Some("recovered") => {
                let Some(rm) = unique_names(r.get("recovered")) else { return false };
                rec_tips.insert(sha.to_owned());
                rec_seen.extend(rm);
            }
            _ => return false,
        }
    }
    rec_lands.into_iter().collect::<BTreeSet<_>>() == rec_tips && rec_mods.into_iter().collect::<BTreeSet<_>>() == rec_seen
}

fn host_slow(load: &Map<String, Value>, host: Option<&str>, raw: Option<&str>) -> bool {
    let speed = |r: &Value| r.as_object().and_then(|o| o.get("speed")).filter(|v| !v.is_boolean()).and_then(Value::as_f64);
    let Some(mine) = host.and_then(|h| load.get(h)).and_then(speed) else { return false };
    let best = load
        .iter()
        .filter(|(h, _)| Some(h.as_str()) != raw)
        .filter_map(|(_, r)| speed(r))
        .fold(None, |acc: Option<f64>, s| Some(acc.map_or(s, |a| a.max(s))));
    best.is_some_and(|b| mine < SLOW_FACTOR * b)
}

pub(crate) fn pressured_reds(judged: &Map<String, Value>) -> Vec<String> {
    let confirmed = judged.get("confirm_nodes").and_then(Value::as_object).filter(|m| !m.is_empty());
    let raw = judged.get("module_nodes").and_then(Value::as_object);
    let titled = confirmed.or(raw);
    let mut names: BTreeSet<&str> = BTreeSet::new();
    if let Some(m) = titled {
        names.extend(m.keys().map(String::as_str));
    }
    if let Some(m) = raw {
        names.extend(m.keys().map(String::as_str));
    }
    let empty = Map::new();
    let load = judged.get("node_load").and_then(Value::as_object).unwrap_or(&empty);
    let mut out = Vec::new();
    for test in judged.get("red").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        let module = names.iter().copied().filter(|m| test == *m || test.starts_with(&format!("{m}."))).max_by_key(|m| m.len());
        let host = module.and_then(|m| titled.and_then(|t| t.get(m))).and_then(Value::as_str);
        let first = module.and_then(|m| raw.and_then(|r| r.get(m))).and_then(Value::as_str);
        let raw_other = first.filter(|f| Some(*f) != host);
        let quiet = host
            .and_then(|h| load.get(h))
            .and_then(Value::as_object)
            .and_then(|r| r.get("quiet_cores"))
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_f64);
        if host_slow(load, host, raw_other) || quiet.is_some_and(|q| q <= 0.0) {
            out.push(test.to_owned());
        }
    }
    out.sort();
    out
}

#[derive(Clone, Debug)]
pub(crate) struct MainView {
    pub colour: &'static str,
    pub why: Option<String>,
    pub provenance: &'static str,
}

pub(crate) fn mainstate_view(judged: &Map<String, Value>) -> MainView {
    let provenance = if judged.get("incremental").is_some_and(|v| !v.is_null()) {
        "incremental"
    } else if judged.get("whole").and_then(Value::as_bool) == Some(true) {
        "whole"
    } else {
        "focused"
    };
    let unknown = |why: String| MainView { colour: "UNKNOWN", why: Some(why), provenance };
    let Some(sha) = judged.get("sha").and_then(Value::as_str).filter(|s| is_sha40(s)) else {
        return unknown("incomplete keeper publication".into());
    };
    if judged.get("tree").and_then(Value::as_str).is_none_or(|s| !is_sha40(s))
        || judged.get("by").and_then(Value::as_str).is_none_or(str::is_empty)
        || timestamp(judged.get("at")).is_none()
        || timestamp(judged.get("published_at")).is_none()
        || judged.get("whole").and_then(Value::as_bool).is_none()
        || judged.get("suite").and_then(Value::as_bool).is_none()
        || judged.get("green").and_then(Value::as_bool).is_none()
        || judged.get("modules").and_then(Value::as_i64).is_none_or(|n| n <= 0)
    {
        return unknown("incomplete keeper publication".into());
    }
    let (Some(red), Some(unread), Some(_new)) =
        (unique_names(judged.get("red")), unique_names(judged.get("unread")), unique_names(judged.get("new")))
    else {
        return unknown("incomplete keeper publication".into());
    };
    let Some(order) = judged.get("main_order").and_then(Value::as_object) else {
        return unknown("incomplete keeper publication".into());
    };
    let Some(frontier) = unique_names(order.get("frontier")) else {
        return unknown("incomplete keeper publication".into());
    };
    if order.get("version").and_then(Value::as_i64) != Some(1)
        || frontier.is_empty()
        || !frontier.iter().all(|s| is_sha40(s))
        || !frontier.iter().any(|s| s == sha)
    {
        return unknown("incomplete keeper publication".into());
    }
    if let Some(why) = order.get("why") {
        let Some(w) = why.as_str().filter(|s| !s.is_empty()) else {
            return unknown("incomplete keeper publication".into());
        };
        return unknown(w.to_owned());
    }
    if frontier.len() != 1 {
        return unknown("unrelated judged ancestry".into());
    }
    let pressured = pressured_reds(judged);
    if !unread.is_empty() || !pressured.is_empty() {
        let mut reasons = Vec::new();
        if !unread.is_empty() {
            reasons.push(format!("{} module(s) unread", unread.len()));
        }
        if !pressured.is_empty() {
            reasons.push(format!("{} red(s) confirmed only under load", pressured.len()));
        }
        return unknown(reasons.join("; "));
    }
    if let Some(inc) = judged.get("incremental").filter(|v| !v.is_null()) {
        if !incremental_valid(inc) {
            return unknown("incomplete incremental provenance".into());
        }
    }
    let whole = judged.get("whole").and_then(Value::as_bool) == Some(true);
    let suite = judged.get("suite").and_then(Value::as_bool) == Some(true);
    let green = judged.get("green").and_then(Value::as_bool) == Some(true);
    if green && (!red.is_empty() || !whole || !suite) {
        return unknown("inconsistent whole-suite green provenance".into());
    }
    if !red.is_empty() {
        MainView { colour: "RED", why: None, provenance }
    } else if whole && suite && green {
        if judged.get("incremental").is_some_and(|v| !v.is_null()) {
            MainView { colour: "PROVISIONAL", why: Some("incremental: no whole-suite run on this tip yet".into()), provenance }
        } else {
            MainView { colour: "GREEN", why: None, provenance }
        }
    } else {
        unknown("not a whole-suite green publication".into())
    }
}

pub(crate) fn publication_order(judged: &Map<String, Value>, tip: &str, tree: &str, top: &Path, bound: Duration) -> (Value, bool) {
    let mut candidates: Vec<String> = judged
        .get("main_order")
        .and_then(Value::as_object)
        .and_then(|o| o.get("frontier"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| judged.get("sha").and_then(Value::as_str).map(|s| vec![s.to_owned()]).unwrap_or_default());
    if !candidates.iter().any(|c| c == tip) {
        candidates.push(tip.to_owned());
    }
    if !candidates.iter().all(|s| is_sha40(s)) {
        return (json!({"version": 1, "frontier": [tip], "why": "unreadable judged ancestry"}), false);
    }
    let id = git::run(top, &["show", "--no-patch", "--format=%H:%T", tip], bound, &[]);
    if !id.ok() || git::py_strip(&id.out) != format!("{tip}:{tree}") {
        return (json!({"version": 1, "frontier": candidates, "why": "unreadable judged ancestry"}), false);
    }
    let mut args = vec!["merge-base", "--independent"];
    args.extend(candidates.iter().map(String::as_str));
    let mb = git::run(top, &args, bound, &[]);
    let mut frontier: Vec<String> = mb.out.split_whitespace().map(str::to_owned).collect();
    if !mb.ok() || frontier.is_empty() || !frontier.iter().all(|s| candidates.contains(s)) {
        return (json!({"version": 1, "frontier": candidates, "why": "unreadable judged ancestry"}), false);
    }
    frontier.sort();
    frontier.dedup();
    let stale = !frontier.iter().any(|s| s == tip);
    let mut obj = Map::new();
    obj.insert("version".into(), json!(1));
    obj.insert("frontier".into(), json!(frontier));
    if frontier.len() > 1 {
        obj.insert("why".into(), json!("unrelated judged ancestry"));
    }
    (Value::Object(obj), stale)
}

// --------------------------------------------------------------------------- formatting & read modes

pub(crate) fn when_fmt(at: Option<&Value>) -> String {
    let Some(secs) = timestamp(at) else { return "?".into() };
    let z = fleetd_infra::time::Zone::local();
    let s = secs as i64;
    let (_, month, day) = z.date_at(s);
    let day_s = (s + z.offset_at(s)).rem_euclid(86400);
    format!("{month:02}-{day:02} {:02}:{:02}", day_s / 3600, (day_s % 3600) / 60)
}

pub(crate) fn pass_bound(wall: i64, queue: i64, reconcile: i64, retries: i64, resubmits: i64) -> i64 {
    2 * (1 + retries + resubmits) * (queue + wall + CANCEL_GRACE_S + reconcile)
}

pub(crate) fn bound_refusal(conf: &Conf, unit_timeout_s: i64) -> Option<String> {
    if conf.part_wall_s <= 0 {
        return None;
    }
    let reconcile = if conf.reconcile_ambiguous { conf.reconcile_timeout_s } else { 0 };
    let bound = pass_bound(conf.part_wall_s, conf.queue_allowance_s, reconcile, conf.overdue_retries, conf.cancelled_retries);
    let least = bound + conf.pass_bound_margin_s;
    if unit_timeout_s >= least {
        return None;
    }
    Some(format!(
        "keeper_lag.timeout_s is {unit_timeout_s} s, under this pass's bound of {bound} s plus tasks.trunk_keeper.pass_bound_margin_s's {} s margin: systemd would end the pass before `--overdue` could read it. Raise keeper_lag.timeout_s to {least} or more",
        conf.pass_bound_margin_s
    ))
}

pub(crate) fn overdue_line(state: &Map<String, Value>, now: f64) -> Option<String> {
    let running = state.get("running").and_then(Value::as_object)?;
    let bound = timestamp(running.get("bound_s"))?;
    let at = timestamp(running.get("at"))?;
    if now - at <= bound {
        return None;
    }
    let sha = running.get("sha").and_then(Value::as_str).unwrap_or("?");
    Some(format!(
        "OVERDUE: a judging pass of main {} has run {} min, past its recorded bound of {} min (tasks.trunk_keeper.part_wall_s with queue, cancel and reconciliation allowances)",
        short(sha),
        ((now - at) / 60.0).floor() as i64,
        (bound / 60.0).floor() as i64
    ))
}

pub(crate) fn running_lines(state: &Map<String, Value>, state_dir: Option<&Path>, now: f64) -> Vec<String> {
    let Some(running) = state.get("running").and_then(Value::as_object) else { return Vec::new() };
    let sha = running.get("sha").and_then(Value::as_str).unwrap_or("?");
    let late = overdue_line(state, now).map(|s| format!(" {s}")).unwrap_or_default();
    let why = running.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|w| format!("; {w}")).unwrap_or_default();
    let mut lines = vec![format!("  running: main {} since {}{}{}", short(sha), when_fmt(running.get("at")), late, why)];
    if let Some(held) = running.get("requests").and_then(Value::as_object).and_then(|r| r.get("no_verdict")).and_then(Value::as_array) {
        for row in held.iter().filter_map(Value::as_object) {
            let cancelled = row.get("kind").and_then(Value::as_str) == Some("cancelled");
            let word = if cancelled { "resubmit" } else { "retry" };
            let where_ = if cancelled { "on any node" } else { "on another node" };
            lines.push(format!(
                "  no verdict yet: part {} ({} module(s)) on {}: {}; {} {} of {} {} since {}",
                row.get("part").and_then(Value::as_str).unwrap_or("?"),
                row.get("modules").map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
                row.get("node").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("no node"),
                row.get("why").and_then(Value::as_str).unwrap_or("?"),
                word,
                row.get("retry").map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
                row.get("of").map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
                where_,
                when_fmt(row.get("at")),
            ));
        }
    }
    if let Some(dir) = state_dir {
        lines.extend(unplaced_lines(running, dir));
    }
    lines
}

fn unplaced_lines(running: &Map<String, Value>, state_dir: &Path) -> Vec<String> {
    let patience = running
        .get("conf")
        .and_then(Value::as_object)
        .and_then(|c| c.get("tasks.trunk_keeper.placement_patience_s"))
        .and_then(Value::as_f64)
        .unwrap_or(300.0);
    let Some(log) = running.get("log").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Vec::new() };
    if patience <= 0.0 {
        return Vec::new();
    }
    let log_path = state_dir.join(log);
    let (Some(folder), Some(base)) = (log_path.parent(), log_path.file_name().and_then(|s| s.to_str())) else {
        return Vec::new();
    };
    let prefix = format!("{base}.");
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut names: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix)))
        .collect();
    names.sort();
    let Ok(acc_re) = Regex::new(r"(?m)^fab: job (\S+?): ACCEPTED - \((.*)\)\s*$") else { return Vec::new() };
    let Ok(age_re) = Regex::new(r"queued age (\d+)s since submission") else { return Vec::new() };
    let mut out = Vec::new();
    for path in names {
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(_) => continue, // fail-open-allow: unplaced_lines skips unreadable part files (diagnostic only, never a verdict)
        };
        let text = String::from_utf8_lossy(&bytes);
        let Some(cap) = acc_re.captures_iter(&text).last() else { continue };
        let (job, reason) = (&cap[1], &cap[2]);
        let done_pat = format!(r"(?m)^fab: job {}: (DISPATCHED|RUNNING|SUCCEEDED|FAILED|CANCELLED)\b", job.replace('.', r"\."));
        if Regex::new(&done_pat).is_ok_and(|re| re.is_match(&text)) {
            continue;
        }
        let waited: f64 = age_re.captures(reason).and_then(|c| c[1].parse().ok()).unwrap_or(-1.0);
        if waited < patience {
            continue;
        }
        let clean: String = reason.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
        out.push(format!(
            "  unplaced: job {job} has waited {}s with no attempt (tasks.trunk_keeper.placement_patience_s {}s): {clean}",
            waited as i64, patience as i64
        ));
    }
    out
}

pub(crate) fn ledger_rows(state_dir: &Path) -> Vec<Map<String, Value>> {
    let bytes = match read_regular(&state_dir.join(LEDGER)) {
        Ok(b) => b,
        Err(_) => return Vec::new(), // fail-open-allow: ledger_rows returns [] when the land ledger does not read
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| fleetd_infra::json::decode::<Value>(l.as_bytes()).ok())
        .filter_map(|v| v.as_object().cloned())
        .filter(|o| o.get("sha").and_then(Value::as_str).is_some())
        .collect()
}

pub(crate) fn landed_tips(top: &Path, reference: &str, bound: Duration, state_dir: &Path) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = ledger_rows(state_dir).into_iter().filter_map(|r| r.get("sha").and_then(Value::as_str).map(str::to_owned)).collect();
    let ran = git::run(top, &["reflog", "show", "--format=%H", reference], bound, &[]);
    if ran.ok() {
        seen.extend(ran.out.lines().map(str::trim).filter(|s| is_oid(s)).map(str::to_owned));
    }
    seen
}

pub(crate) fn mainline(top: &Path, base: &str, tip: &str, reference: &str, bound: Duration, state_dir: &Path) -> Result<Vec<(String, String)>, String> {
    if git::run(top, &["merge-base", "--is-ancestor", base, tip], bound, &[]).code != 0 {
        return Ok(Vec::new());
    }
    let ran = git::run(top, &["rev-list", "--first-parent", "--reverse", &format!("{base}..{tip}")], bound, &[]);
    if !ran.ok() {
        return Err(format!("git rev-list {base}..{tip}: {}", ran.said(200)));
    }
    let first: Vec<String> = ran.out.lines().map(str::trim).filter(|s| is_oid(s)).map(str::to_owned).collect();
    if first.is_empty() {
        return Ok(Vec::new());
    }
    let mut known = landed_tips(top, reference, bound, state_dir);
    known.insert(base.to_owned());
    known.insert(tip.to_owned());
    let filtered: Vec<String> = first.iter().filter(|s| known.contains(*s)).cloned().collect();
    let seq = if filtered.is_empty() { first } else { filtered };
    let mut steps = Vec::with_capacity(seq.len());
    let mut prev = base.to_owned();
    for cur in seq {
        steps.push((prev, cur.clone()));
        prev = cur;
    }
    Ok(steps)
}

fn scope_line(caller: &Path, judged: &Map<String, Value>, bound: Duration) -> Option<String> {
    let sha = judged.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let asked = short(sha);
    let head = git::run(caller, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], bound, &[]);
    let tip = git::py_strip(&head.out);
    if !head.ok() || tip.is_empty() {
        return Some(format!("judged {asked}; your lane tip is UNKNOWN ({})", head.said(200)));
    }
    let done = git::run(caller, &["merge-base", "--is-ancestor", tip, sha], bound, &[]);
    if done.code == 0 || done.code == 1 {
        Some(format!("judged {asked}; your lane tip {} is {}", short(tip), if done.code == 0 { "IN" } else { "NOT IN" }))
    } else {
        Some(format!("judged {asked}; your lane tip {} is UNKNOWN ({})", short(tip), done.said(200)))
    }
}

fn lands_past(top: &Path, state_dir: &Path, sha: &str, bound: Duration) -> Result<(String, usize), String> {
    let reference = lander::revert::trunk_ref(top, bound)?;
    let tip_r = git::run(top, &["rev-parse", "--verify", "-q", &format!("{reference}^{{commit}}")], bound, &[]);
    let tip = git::py_strip(&tip_r.out);
    if !tip_r.ok() || tip.is_empty() {
        return Err(tip_r.said(200));
    }
    if tip == sha {
        return Ok((tip.to_owned(), 0));
    }
    let rev = git::run(top, &["rev-list", &format!("{sha}..{tip}")], bound, &[]);
    if !rev.ok() {
        return Err(rev.said(200));
    }
    let span: BTreeSet<&str> = rev.out.split_whitespace().collect();
    if span.is_empty() {
        // A rewind also has no forward commits. Only exact tip equality above proves quiet main.
        return Err(format!("main {} is behind the judged tip {}", short(tip), short(sha)));
    }
    let tips = landed_tips(top, &reference, bound, state_dir);
    let count = tips.iter().filter(|t| span.contains(t.as_str())).count().max(1);
    Ok((tip.to_owned(), count))
}

fn unjudged_line(top: &Path, state_dir: &Path, judged: &Map<String, Value>, now: f64, bound: Duration) -> String {
    let sha = judged.get("sha").and_then(Value::as_str).unwrap_or("?");
    let at_val = if timestamp(judged.get("published_at")).is_some() { judged.get("published_at") } else { judged.get("at") };
    let age = match timestamp(at_val).filter(|a| *a <= now) {
        Some(a) => format!("published {}, {} min ago", when_fmt(at_val), ((now - a) / 60.0).floor() as i64),
        None => "published at an unread time".into(),
    };
    match lands_past(top, state_dir, sha, bound) {
        Ok((tip, 0)) => format!("  verdict age: {age}; main {} is the judged tip", short(&tip)),
        Ok((tip, lands)) => format!("  verdict age: {age}; main {} is {lands} land(s) past the judged tip {}, none of them judged", short(&tip), short(sha)),
        Err(why) => format!("  verdict age: {age}; lands since it UNKNOWN ({why})"),
    }
}

/// The checkout a trunk-health read is about, named on its FIRST line (absolute path, and the trunk it resolves:
/// the remote and branch, with the remote's push URL). A seat works one repo and reads other seats' answers all
/// day; a verdict about another checkout used to read exactly like a verdict about the caller's. `fleet land` names
/// its checkout the same way on its first line (`fleet land: started, pid N, <realpath>`); this is the keeper's
/// read spelling of that shape, and it prepends the answer without changing what the answer computes.
pub(crate) fn repository_line(top: &Path) -> String {
    let trunk = match lander::trunk_of(top) {
        Ok((remote, branch)) => {
            let ran = git::run(top, &["remote", "get-url", "--push", &remote], LOCAL_GIT_TIMEOUT, &[]);
            let url = git::py_strip(&ran.out);
            if ran.ok() && !url.is_empty() {
                format!("trunk {branch} -> {remote} ({url})")
            } else {
                format!("trunk {branch} -> {remote} (no push URL configured)")
            }
        }
        Err(why) => format!("trunk UNKNOWN ({})", why.split("; ").next().unwrap_or(&why)),
    };
    format!("{SPELLING}: repository {}: {trunk}", top.display())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_lines(
    state: &Map<String, Value>,
    every: bool,
    caller: Option<&Path>,
    trunk: Option<(&Path, &Path)>,
    conf: Option<&Conf>,
    state_dir: Option<&Path>,
    now: f64,
) -> (Vec<String>, i32) {
    let dir = state_dir.or_else(|| trunk.map(|(_, d)| d));
    let Some(judged) = state.get("judged").and_then(Value::as_object).filter(|j| j.get("sha").and_then(Value::as_str).is_some_and(|s| !s.is_empty())) else {
        let mut out = vec!["fab ci trunk: trunk UNKNOWN \u{2014} the trunk keeper has judged nothing on this repository yet".into()];
        out.extend(running_lines(state, dir, now));
        return (out, RC_UNKNOWN);
    };
    let fact = mainstate_view(judged);
    let sha = judged.get("sha").and_then(Value::as_str).unwrap_or("?");
    let red: Vec<&str> = judged.get("red").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let new: Vec<&str> = judged.get("new").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let unread: Vec<&str> = judged.get("unread").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let raw_red_n = judged.get("raw_red").and_then(Value::as_array).map_or(0, Vec::len);
    let flaky_n = judged.get("flaky").and_then(Value::as_array).map_or(0, Vec::len);
    let node = judged.get("node").and_then(Value::as_str).unwrap_or("?");
    let log = judged.get("log").and_then(Value::as_str).unwrap_or("?");
    let confirmed = if judged.get("confirmed").and_then(Value::as_str) == Some("alone") { "confirmed alone" } else { "on first sight" };
    let runs_word = runs_words(judged);
    let runs_note = if runs_word.is_empty() { String::new() } else { format!("; runs: {runs_word}") };
    let run_isolation: Vec<&str> = judged
        .get("runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("isolation").and_then(Value::as_str))
        .collect();
    let attr = match judged.get("attribution") {
        Some(Value::Object(m)) => m.get("state").and_then(Value::as_str).unwrap_or("UNKNOWN"),
        Some(Value::String(s)) => s.as_str(),
        _ => "UNKNOWN",
    };
    let env_word = match judged.get("isolated_home").and_then(Value::as_bool) {
        Some(true) => "isolated".to_owned(),
        Some(false) => "ambient".to_owned(),
        None if !run_isolation.is_empty() => {
            let mut words = run_isolation.clone();
            words.dedup();
            format!("fab {}", words.join(" / "))
        }
        None => "UNKNOWN".to_owned(),
    };
    let ran = if fact.provenance == "incremental" {
        "incremental re-run"
    } else if judged.get("whole").and_then(Value::as_bool) == Some(true) {
        "whole suite"
    } else {
        "module subset"
    };
    let bound = Duration::from_secs(conf.map_or(60, |c| c.git_timeout_s.max(5)) as u64);
    let stale_note = match (trunk, conf) {
        (Some((top, sd)), Some(c)) => {
            let bounds = c.freshness_bounds();
            let counted = match lands_past(top, sd, sha, bound) {
                Ok((_, n)) => super::mainstate::Lands::Count(n as u64),
                Err(e) => super::mainstate::Lands::Unread(e),
            };
            let fact = super::mainstate::freshness(&Value::Object(judged.clone()), now, Some(&bounds), &counted);
            (fact.state != "fresh").then(|| format!("verdict UNKNOWN ({})", super::mainstate::parenthetical(&fact)))
        }
        _ => None,
    };
    let head = if let Some(ref stale) = stale_note {
        format!(
            "fab ci trunk: trunk UNKNOWN ({stale}) \u{2014} the trunk keeper's {ran} on main {} ({}): {} red, {confirmed} ({} new); raw {raw_red_n} red on {node}{runs_note}; {flaky_n} flaky; {} module(s) unread; attribution {attr}; env={env_word}; log {log}",
            short(sha), when_fmt(judged.get("at")), red.len(), new.len(), unread.len()
        )
    } else {
        format!(
            "fab ci trunk: trunk {} \u{2014} the trunk keeper's {ran} on main {} ({}): {} red, {confirmed} ({} new); raw {raw_red_n} red on {node}{runs_note}; {flaky_n} flaky; {} module(s) unread; attribution {attr}; env={env_word}; log {log}",
            fact.colour, short(sha), when_fmt(judged.get("at")), red.len(), new.len(), unread.len()
        )
    };
    let mut lines = vec![head];
    if let Some(c) = caller {
        if let Some(s) = scope_line(c, judged, bound) {
            lines.push(s);
        }
    }
    if let Some((top, sd)) = trunk {
        lines.push(unjudged_line(top, sd, judged, now, bound));
    }
    if let Some(culprit) = judged.get("attribution").and_then(Value::as_object).and_then(|a| a.get("culprit")).and_then(Value::as_str) {
        lines.push(format!("  first red at {}", short(culprit)));
    }
    lines.extend(running_lines(state, dir, now));
    for t in if every { &red } else { &new } {
        let tag = if new.contains(t) { " (new)" } else { "" };
        lines.push(format!("  red {t}{tag}"));
    }
    for m in &unread {
        lines.push(format!("  unread {m}"));
    }
    if let Some(diag) = judged.get("diagnostics").and_then(Value::as_object) {
        for (m, v) in diag {
            if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                lines.push(format!("  why {m}: {s}"));
            }
        }
    }
    let rc = if stale_note.is_some() {
        RC_UNKNOWN
    } else if fact.colour == "RED" {
        RC_RED
    } else if fact.colour == "GREEN" {
        RC_OK
    } else {
        RC_UNKNOWN
    };
    (lines, rc)
}

pub(crate) fn abandon_by_hand(state_dir: &Path, sha: &str, seat: Option<&str>, now: f64) -> Result<(String, i32), String> {
    let lock_path = state_dir.join(LOCK);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let _guard = match LockGuard::try_exclusive(&lock_path) {
        Ok(g) => g,
        Err(e) if e.kind() == ErrorKind::WouldBlock => {
            return Ok((
                format!("fab ci trunk: refused: a live keeper pass holds {}; stop its unit first, then abandon its record", lock_path.display()),
                RC_USAGE,
            ));
        }
        Err(e) => return Err(format!("acquiring {}: {e}", lock_path.display())),
    };
    let mut state = load(state_dir)?;
    let pending = state.get("running").and_then(Value::as_object).and_then(|r| r.get("sha")).and_then(Value::as_str).map(str::to_owned);
    let Some(pending_sha) = pending.filter(|p| p.starts_with(sha)) else {
        let shown = state
            .get("running")
            .and_then(Value::as_object)
            .and_then(|r| r.get("sha"))
            .and_then(Value::as_str)
            .map(short)
            .unwrap_or("none");
        return Ok((format!("fab ci trunk: refused: no pending pass on {sha} (pending: {shown})"), RC_USAGE));
    };
    let by_note = seat.filter(|s| !s.is_empty()).map(|s| format!(" by {s}")).unwrap_or_default();
    abandon_pass(&mut state, &format!("abandoned by hand{by_note} (fab ci trunk --abandon)"), now, seat);
    write_judging(state_dir, &state)?;
    Ok((format!("keeper: abandoned the pending pass on {}; the next pass judges main fresh", short(&pending_sha)), RC_OK))
}

pub(crate) fn verdict_lines(state_dir: &Path, sha: &str) -> (Vec<String>, Value, i32) {
    let path = state_dir.join(VERDICTS);
    let (rows, problem) = match read_regular(&path) {
        Ok(bytes) => {
            let mut parsed = Vec::new();
            let mut bad = None;
            for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
                match fleetd_infra::json::decode::<Value>(line.as_bytes()) {
                    Ok(Value::Object(m)) => parsed.push(m),
                    _ => {
                        bad = Some("corrupt verdict row".to_owned());
                        break;
                    }
                }
            }
            (parsed, bad)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (Vec::new(), None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    let mine: Vec<Map<String, Value>> = rows
        .into_iter()
        .filter(|r| r.get("sha").and_then(Value::as_str).is_some_and(|s| s.starts_with(sha)))
        .collect();
    let mut lines = Vec::new();
    for r in &mine {
        let jobs: Vec<&str> = r.get("jobs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let stood = r.get("stood_on").and_then(Value::as_str).map(|s| format!(", stood on {s}")).unwrap_or_default();
        let cur = if r.get("current").and_then(Value::as_bool) == Some(true) {
            "current when published".to_owned()
        } else {
            format!("outranked by the verdict on {}", short(r.get("superseded_by").and_then(Value::as_str).unwrap_or("?")))
        };
        lines.push(format!(
            "fab ci trunk: verdict {}: {}, {} ({} of {} modules, {} red, {} unread{stood}), published {}; {cur}; jobs {}; log {}",
            r.get("id").and_then(Value::as_str).unwrap_or("?"),
            r.get("verdict").and_then(Value::as_str).unwrap_or("?"),
            r.get("provenance").and_then(Value::as_str).unwrap_or("?"),
            r.get("modules").map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
            r.get("suite_modules").map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
            r.get("red").and_then(Value::as_i64).unwrap_or(0),
            r.get("unread").and_then(Value::as_i64).unwrap_or(0),
            when_fmt(r.get("published_at")),
            if jobs.is_empty() { "none recorded".into() } else { jobs.join(", ") },
            r.get("log").and_then(Value::as_str).unwrap_or("?"),
        ));
    }
    if let Some(ref err) = problem {
        lines.push(format!("fab ci trunk: the keeper's verdict history does not read: {err}"));
    }
    if mine.is_empty() {
        lines.push(format!("fab ci trunk: no verdict or release on {sha} is recorded (the keeper appends to {})", path.display()));
    }
    let verdicts: Vec<Value> = mine.into_iter().map(Value::Object).collect();
    let ok = !verdicts.is_empty() && problem.is_none();
    let doc = json!({"sha": sha, "verdicts": verdicts, "releases": [], "acts": []});
    (lines, doc, if ok { RC_OK } else { RC_UNKNOWN })
}

// --------------------------------------------------------------------------- attribute run record & aux files

pub(crate) fn read_run(state_dir: &Path) -> Result<Map<String, Value>, String> {
    read_json_object(&state_dir.join(ATTRIBUTE_RUN), &format!("the attribution run record {ATTRIBUTE_RUN}"))
}

pub(crate) fn write_run(state_dir: &Path, rec: &Map<String, Value>) -> Result<(), String> {
    write_json_atomic(&state_dir.join(ATTRIBUTE_RUN), &Value::Object(rec.clone()))
}

pub(crate) type PostFn<'a> = &'a mut dyn FnMut(&str, &str, Option<&str>) -> Option<String>;

pub(crate) fn attribute_run(
    state_dir: &Path,
    conf: &Conf,
    project: &str,
    now: f64,
    post: PostFn<'_>,
) -> Result<Option<String>, String> {
    let mut rec = read_run(state_dir)?;
    if rec.get("started").is_some_and(|v| !v.is_null()) && rec.get("ended").is_none_or(Value::is_null) {
        let unfinished = rec.get("unfinished").and_then(Value::as_i64).unwrap_or(0) + 1;
        rec.insert("unfinished".into(), json!(unfinished));
        if let Some(started) = rec.remove("started") {
            rec.insert("last_unfinished".into(), started);
        }
    }
    let after = conf.attribute_backoff_after.max(1);
    let count = rec.get("unfinished").and_then(Value::as_i64).unwrap_or(0);
    if count >= after {
        let shift = (count - after).clamp(0, 20) as u32;
        let wait_min = conf.attribute_backoff_max_min.min(conf.attribute_backoff_min.saturating_mul(1_i64 << shift));
        let last_unfin = timestamp(rec.get("last_unfinished")).unwrap_or(now);
        let until = last_unfin + (wait_min as f64) * 60.0;
        if rec.get("noticed").and_then(Value::as_bool) != Some(true) {
            let seat = conf.escalation_seat.as_str();
            let room = if conf.room.is_empty() { project } else { conf.room.as_str() };
            let at_seat = if seat.is_empty() { String::new() } else { format!("@{seat} ") };
            let text = format!(
                "[ACT] {at_seat}trunk keeper: the attribution pass (fab ci trunk --attribute) ended {count} times in a row without finishing, the last begun {}. It backs off: the next pass after {}.",
                when_fmt(Some(&json!(last_unfin))),
                when_fmt(Some(&json!(until)))
            );
            let refused = post(room, &text, (!seat.is_empty()).then_some(seat));
            rec.insert("noticed".into(), json!(refused.is_none()));
        }
        if now < until {
            write_run(state_dir, &rec)?;
            return Ok(Some(format!(
                "keeper: attribution backs off until {}: {count} pass(es) in a row ended without finishing (tasks.trunk_keeper.attribute_backoff_after)",
                when_fmt(Some(&json!(until)))
            )));
        }
    }
    rec.insert("started".into(), json!(now));
    rec.insert("ended".into(), Value::Null);
    write_run(state_dir, &rec)?;
    Ok(None)
}

pub(crate) fn attribute_ended(state_dir: &Path, now: f64) -> Result<Vec<String>, String> {
    let rec = read_run(state_dir)?;
    let count = rec.get("unfinished").and_then(Value::as_i64).unwrap_or(0);
    let mut done = Map::new();
    if let Some(s) = rec.get("started") {
        done.insert("started".into(), s.clone());
    }
    done.insert("ended".into(), json!(now));
    done.insert("unfinished".into(), json!(0));
    write_run(state_dir, &done)?;
    Ok(if count > 0 { vec![format!("keeper: attribution finished after {count} pass(es) that did not")] } else { Vec::new() })
}

pub(crate) fn read_walls(state_dir: &Path) -> Result<Walls, String> {
    let doc = read_json_object(&state_dir.join(WALLS), "the keeper walls")?;
    Ok(doc.into_iter().filter_map(|(k, v)| v.as_f64().filter(|w| *w > 0.0 && w.is_finite()).map(|w| (k, w))).collect())
}

pub(crate) fn write_walls(state_dir: &Path, prior: &Walls, took: &Walls, present: &BTreeSet<String>) -> Result<(), String> {
    let mut merged = Map::new();
    for (k, v) in prior {
        if present.contains(k) {
            merged.insert(k.clone(), json!(v));
        }
    }
    for (k, v) in took {
        if *v > 0.0 && v.is_finite() {
            merged.insert(k.clone(), json!((v * 100.0).round() / 100.0));
        }
    }
    write_json_atomic(&state_dir.join(WALLS), &Value::Object(merged))
}

pub(crate) fn read_cores(state_dir: &Path) -> Result<Map<String, Value>, String> {
    read_json_object(&state_dir.join(CORES), "the keeper cores census")
}

pub(crate) fn keeper_speeds(state_dir: &Path, conf: &Conf, now: f64) -> Result<Speeds, String> {
    if conf.throughput_parts <= 0 {
        return Ok(Speeds::new());
    }
    let doc = read_json_object(&state_dir.join(THROUGHPUT), "the keeper throughput record")?;
    let samples = doc.get("parts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    Ok(node_throughput(samples, conf.throughput_parts, conf.throughput_min_parts, conf.throughput_max_age_s as f64, now))
}

pub(crate) fn append_verdict(state_dir: &Path, row: &Value) -> Result<(), String> {
    let path = state_dir.join(VERDICTS);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let mut existing = match read_regular(&path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    let line = dumps_value(row, None, true);
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    existing.push_str(&line);
    existing.push('\n');
    replace_atomic(&path, existing.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("writing {}: {e}", path.display()))
}

pub(crate) fn append_flaked(state_dir: &Path, row: &Value) -> Result<(), String> {
    let path = state_dir.join(FLAKES);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let lock = path.with_extension("jsonl.lock");
    let _guard = LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(30), Duration::from_millis(20))
        .map_err(|e| format!("acquiring {}: {e}", lock.display()))?;
    let mut existing = match read_regular(&path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    let line = dumps_value(row, None, true);
    if existing.lines().any(|l| l.trim() == line.trim()) {
        return Ok(()); // the same sighting read again: one row, never two
    }
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    existing.push_str(&line);
    existing.push('\n');
    replace_atomic(&path, existing.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("writing {}: {e}", path.display()))
}

pub(crate) fn remember_green(state: &mut Map<String, Value>, judged: &Map<String, Value>) {
    let fact = mainstate_view(judged);
    if fact.colour != "GREEN" || fact.provenance != "whole" {
        return;
    }
    let mut entry = Map::new();
    for k in GREEN_KEYS {
        if let Some(v) = judged.get(k) {
            entry.insert(k.into(), v.clone());
        }
    }
    let sha = judged.get("sha").and_then(Value::as_str).unwrap_or("");
    let mut ring: Vec<Value> = state
        .get(HISTORY)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.get("sha").and_then(Value::as_str) != Some(sha))
        .collect();
    ring.push(Value::Object(entry));
    if ring.len() > HISTORY_KEPT {
        let drop = ring.len() - HISTORY_KEPT;
        ring.drain(..drop);
    }
    state.insert(HISTORY.into(), Value::Array(ring));
}

fn release_evidence(judged: &Map<String, Value>) -> bool {
    if judged.get("late_ancestor").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if judged.get("whole").and_then(Value::as_bool) != Some(true)
        || judged.get("suite").and_then(Value::as_bool) != Some(true)
        || !judged.get("unread").and_then(Value::as_array).is_some_and(Vec::is_empty)
    {
        return false;
    }
    let fact = mainstate_view(judged);
    if matches!(fact.colour, "GREEN" | "PROVISIONAL" | "RED") {
        return true;
    }
    let mut no_load = judged.clone();
    no_load.insert("node_load".into(), Value::Object(Map::new()));
    mainstate_view(&no_load).colour == "RED"
}

pub(crate) fn remember_release(state: &mut Map<String, Value>, judged: &Map<String, Value>) {
    if !release_evidence(judged) {
        return;
    }
    let Some(sha) = judged.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let pub_at = timestamp(judged.get("published_at")).unwrap_or(0.0);
    let mut entry = Map::new();
    for k in RELEASE_KEYS {
        if let Some(v) = judged.get(k) {
            entry.insert(k.into(), v.clone());
        }
    }
    let existing: Vec<Value> = state
        .get(RELEASE_HISTORY)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut ring = Vec::with_capacity(existing.len() + 1);
    for old in existing {
        if old.get("sha").and_then(Value::as_str) == Some(sha) {
            if timestamp(old.get("published_at")).is_some_and(|at| at >= pub_at) {
                return;
            }
            continue;
        }
        ring.push(old);
    }
    ring.push(Value::Object(entry));
    if ring.len() > HISTORY_KEPT {
        let drop = ring.len() - HISTORY_KEPT;
        ring.drain(..drop);
    }
    state.insert(RELEASE_HISTORY.into(), Value::Array(ring));
}

pub(crate) fn trim_episodes(book: &mut Vec<Value>, kept: usize, now: f64) {
    let closed: Vec<usize> = book
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.get("state").and_then(Value::as_str) != Some(OPEN) && e.get("notice_pending").and_then(Value::as_bool) != Some(true)
        })
        .map(|(i, _)| i)
        .collect();
    if closed.len() <= kept {
        return;
    }
    let cut = now - 7.0 * 86400.0;
    let mut past: Vec<usize> = closed
        .iter()
        .copied()
        .filter(|&i| timestamp(book[i].get("first_red_at")).is_none_or(|t| t < cut))
        .collect();
    let max_drop = closed.len() - kept;
    if past.len() > max_drop {
        past.truncate(max_drop);
    }
    let drop_set: BTreeSet<usize> = past.into_iter().collect();
    let mut idx = 0;
    book.retain(|_| {
        let keep = !drop_set.contains(&idx);
        idx += 1;
        keep
    });
}

pub(crate) fn parse_period_s(spec: &str) -> f64 {
    let mut total = 0.0;
    for word in spec.split_whitespace() {
        let split = word.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(word.len());
        let Ok(n) = word[..split].parse::<f64>() else { return 0.0 };
        let mult = match &word[split..] {
            "" | "s" | "sec" | "second" | "seconds" => 1.0,
            "m" | "min" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hour" | "hours" => 3600.0,
            "d" | "day" | "days" => 86400.0,
            _ => return 0.0,
        };
        total += n * mult;
    }
    if total.is_finite() && total > 0.0 { total } else { 0.0 }
}
