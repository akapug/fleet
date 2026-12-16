//! The keeper's current-main contract (gen3 land/mainstate.py at a8e73dcfbc): what one publication of the trunk keeper's
//! record (`.state/trunk-keeper.json`, its `judged` row) says about main, and how fresh it is. No journal, file or process
//! read here; every reader of the record grades it through this one owner, so one verdict reads one colour everywhere.
//!
//! Ported: `timestamp`, `age`, `freshness` (with fleetd/staleage.py `bounds`, `age` and `parenthetical`),
//! `incremental_valid`, `slow`, `red_pressure`, `view` and `charge` (`charged` is `JudgedRow::charged`). Not ported here:
//! `verdict_id`, `ledger_charge`,
//! `publication_order` and `release_proposal` (the verdict ledger's backfill, the publisher's own frontier and the release
//! follow's proposal are their readers', none of them a resident watch's).

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// gen3 GREEN_WORDS.
const GREEN_WORDS: [&str; 2] = ["PASS", "NO NEW RED"];
/// gen3 BOUNDS: the three fab settings every reader grades a verdict's freshness by.
pub const STALE_S: &str = "tasks.trunk_keeper.verdict_stale_s";
pub const BROKEN_S: &str = "tasks.trunk_keeper.verdict_broken_s";
pub const UNJUDGED_MAX: &str = "tasks.trunk_keeper.unjudged_lands_max";
/// gen3 SLOW_FACTOR.
const SLOW_FACTOR: f64 = 0.7;

/// gen3 `timestamp`: a finite positive number (a bool is not one).
pub fn timestamp(v: Option<&Value>) -> bool {
    v.and_then(Value::as_f64).is_some_and(|t| t.is_finite() && t > 0.0) && !v.is_some_and(Value::is_boolean)
}

fn ts(v: Option<&Value>) -> Option<f64> {
    timestamp(v).then(|| v.and_then(Value::as_f64)).flatten()
}

fn is_sha(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// gen3 `_names`: a list of distinct non-empty strings.
fn names(v: Option<&Value>) -> Option<Vec<&str>> {
    let list: Vec<&str> = v?.as_array()?.iter().map(|x| x.as_str().filter(|s| !s.is_empty())).collect::<Option<_>>()?;
    (list.iter().collect::<BTreeSet<_>>().len() == list.len()).then_some(list)
}

fn set<'a>(v: &[&'a str]) -> BTreeSet<&'a str> {
    v.iter().copied().collect()
}

/// gen3 `age`: seconds since the keeper published `judged` (`published_at`, else `at`), None when that does not read or
/// is stamped in the future.
pub fn age(judged: &Value, now: f64) -> Option<f64> {
    let at = ts(judged.get("published_at")).or_else(|| ts(judged.get("at")))?;
    (now.is_finite() && now > 0.0 && at <= now).then_some(now - at)
}

/// fleetd/staleage.py `bounds`: (warn, page) in seconds, refusing a pair that cannot order an age.
fn age_bounds(warn: Option<&Value>, page: Option<&Value>) -> Result<(f64, f64), String> {
    let secs = |v: Option<&Value>, name: &str| match v {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|x| x.is_finite() && x >= 0.0) => Ok(n.as_f64().unwrap_or(0.0)),
        other => Err(format!("{name} is {}, not a bound in seconds", other.map_or("None".into(), Value::to_string))),
    };
    let (w, p) = (secs(warn, "the stale bound")?, secs(page, "the broken bound")?);
    if p > 0.0 && w > 0.0 && p < w {
        return Err(format!("the broken bound {p}s is under the stale bound {w}s"));
    }
    Ok((w, p))
}

/// The lands main took past the judged tip, as `freshness` takes them: a count, a caller that does not grade lands, or
/// why the count does not read.
pub enum Lands {
    Count(u64),
    Ungraded,
    Unread(String),
}

/// gen3 `freshness`'s answer: `state` ("fresh", "stale", "broken" or "unknown"), the verdict's age when it reads, the
/// lands count a caller graded by (None for one that does not grade lands, or whose count did not read), and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Fresh {
    pub state: &'static str,
    pub age_s: Option<f64>,
    pub lands: Option<u64>,
    pub why: Option<String>,
}

/// gen3 `freshness` (clock `verdict`, no in-flight grace).
pub fn freshness(judged: &Value, now: f64, bounds: Option<&Map<String, Value>>, lands: &Lands) -> Fresh {
    let counted = match lands {
        Lands::Count(n) => Some(*n),
        _ => None,
    };
    let unknown = |why: String| Fresh { state: "unknown", age_s: None, lands: counted, why: Some(why) };
    let Some(bounds) = bounds else { return unknown("the freshness bounds do not read".into()) };
    let (stale_s, broken_s) = match age_bounds(bounds.get(STALE_S), bounds.get(BROKEN_S)) {
        Ok(b) => b,
        Err(why) => return unknown(why),
    };
    let most = bounds.get(UNJUDGED_MAX).and_then(Value::as_u64);
    if matches!(lands, Lands::Count(_)) && most.is_none() {
        let said = bounds.get(UNJUDGED_MAX).map_or("None".into(), Value::to_string);
        return unknown(format!("{UNJUDGED_MAX} is {said}, not a count of lands"));
    }
    let Some(age_s) = age(judged, now) else {
        return unknown("the verdict's publication time does not read (missing, or stamped in the future)".into());
    };
    // On a quiet main (0 lands past the judged tip), a fresh keeper heartbeat (`checked_at`) proves the keeper timer
    // is alive and main has not moved. Missing/expired `checked_at` or any unjudged land still trips stale/broken.
    let clock_age_s = if matches!(lands, Lands::Count(0)) { ts(judged.get("checked_at")).filter(|&c| c <= now && now - c <= age_s).map_or(age_s, |c| now - c) } else { age_s };
    let state = if broken_s > 0.0 && clock_age_s >= broken_s { "broken" } else if stale_s > 0.0 && clock_age_s >= stale_s { "stale" } else { "fresh" };
    let (state, why) = match (state, lands) {
        ("fresh", Lands::Unread(why)) => ("unknown", Some(why.clone())),
        ("fresh", Lands::Count(n)) if Some(*n) > most => {
            ("stale", Some(format!("{n} land(s) past the judged tip, over {UNJUDGED_MAX}={}", most.unwrap_or(0))))
        }
        _ => (state, None),
    };
    Fresh { state, age_s: Some(age_s), lands: counted, why }
}

/// gen3 `_in_flight`: the keeper's record shows a pass that may stand in for a verdict going stale (the red cap's grace,
/// `freshness(..., grace=True)`): started at or after it, judging another tip, and still inside its own `bound_s`.
pub fn in_flight(running: Option<&Value>, judged_sha: Option<&str>, verdict_at: f64, now: f64) -> bool {
    let Some(r) = running.filter(|r| r.is_object()) else { return false };
    let (at, bound) = (r.get("at"), r.get("bound_s"));
    let sha = r.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty());
    timestamp(at)
        && timestamp(bound)
        && sha.is_some_and(|s| Some(s) != judged_sha)
        && at.and_then(Value::as_f64).is_some_and(|a| (verdict_at..=now).contains(&a) && now - a <= bound.and_then(Value::as_f64).unwrap_or(0.0))
}

/// fleetd/staleage.py `parenthetical` over a `freshness` answer: the words inside a stale reading's own parentheses,
/// `23m old, 17 land(s) unjudged`, or why its age does not read.
pub fn parenthetical(fact: &Fresh) -> String {
    let Some(age_s) = fact.age_s else {
        return fact.why.clone().filter(|w| !w.is_empty()).unwrap_or_else(|| "its age does not read".into());
    };
    let mut said = format!("{} old", fleetd_infra::time::pk_span(age_s));
    if let Some(n) = fact.lands {
        said.push_str(&format!(", {n} land(s) unjudged"));
    } else if let Some(why) = fact.why.as_deref().filter(|w| !w.is_empty()) {
        said.push_str(&format!(", {why}"));
    }
    said
}

/// gen3 `charge` (litany #24): (red, unread) one publication charges, from the publication itself. A red confirmed only
/// under load (`red_pressure` `pressured`, task/12680) charges as unread beside the modules left unread; a readable
/// whole-suite green (or its incremental twin with a complete proof) charges nothing; anything else, and a publication
/// that does not read, charges gen3's UNREAD_CHARGE (one unread).
pub fn charge(judged: Option<&Value>) -> (u64, u64) {
    const UNREAD_CHARGE: (u64, u64) = (0, 1);
    let null = Value::Null;
    let d = judged.filter(|j| j.is_object()).unwrap_or(&null);
    if incomplete(d) {
        return UNREAD_CHARGE;
    }
    let pressured: BTreeSet<String> = red_pressure(d).remove("pressured").unwrap_or_default().into_iter().collect();
    let red = d["red"].as_array().map_or(0, |a| a.iter().filter_map(Value::as_str).filter(|t| !pressured.contains(*t)).count()) as u64;
    let unread = (d["unread"].as_array().map_or(0, Vec::len) + pressured.len()) as u64;
    if red > 0 || unread > 0 {
        return (red, unread);
    }
    let incremental = d.get("incremental").filter(|v| !v.is_null());
    let whole_green = [&d["whole"], &d["suite"], &d["green"]].iter().all(|v| **v == json!(true));
    if whole_green && incremental.is_none_or(incremental_valid) {
        return (0, 0);
    }
    UNREAD_CHARGE
}

/// gen3 `incremental_valid`: a complete composed-coverage witness.
pub fn incremental_valid(proof: &Value) -> bool {
    let part = |k: &str| proof.get(k).filter(|v| v.is_object());
    let (Some(prior), Some(rerun), Some(cleared), Some(recovered)) = (part("prior"), part("rerun"), part("cleared"), part("recovered")) else {
        return false;
    };
    let Some(lands) = proof.get("lands").and_then(Value::as_array).filter(|l| !l.is_empty()) else { return false };
    let (Some(prior_red), Some(rerun_mods), Some(cleared_mods), Some(cleared_red), Some(rec_mods), Some(rec_lands)) = (
        names(prior.get("red")),
        names(rerun.get("modules")),
        names(cleared.get("modules")),
        names(cleared.get("red")),
        names(recovered.get("modules")),
        names(recovered.get("lands")),
    ) else {
        return false;
    };
    if !is_sha(prior.get("sha")) || !timestamp(prior.get("at")) || !timestamp(rerun.get("at")) || rerun_mods.is_empty()
        || !rerun.get("log").and_then(Value::as_str).is_some_and(|l| !l.is_empty())
    {
        return false;
    }
    if set(&prior_red) != set(&cleared_red) || set(&rerun_mods) != set(&cleared_mods).union(&set(&rec_mods)).copied().collect() {
        return false;
    }
    let (mut tips, mut rec_tips, mut rec_found) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for row in lands {
        let sha = row.get("sha").and_then(Value::as_str);
        let said = row.get("said").and_then(Value::as_str);
        let selection = row.get("selection").and_then(Value::as_str);
        if !is_sha(row.get("sha")) || !tips.insert(sha.unwrap_or("")) || !said.is_some_and(|s| GREEN_WORDS.contains(&s))
            || !matches!(selection, Some("own" | "recovered"))
        {
            return false;
        }
        if selection == Some("recovered") {
            let Some(mods) = names(row.get("recovered")) else { return false };
            rec_tips.insert(sha.unwrap_or(""));
            rec_found.extend(mods);
        }
    }
    set(&rec_lands) == rec_tips && set(&rec_mods) == rec_found
}

fn speed(row: Option<&Value>) -> Option<f64> {
    row.filter(|r| r.is_object()).and_then(|r| r.get("speed")).filter(|s| s.is_number()).and_then(Value::as_f64)
}

/// gen3 `slow`: is `host` far slower than the fastest node of this `node_load` reading other than `raw`?
pub fn slow(load: &Map<String, Value>, host: Option<&str>, raw: Option<&str>) -> bool {
    let mine = host.and_then(|h| speed(load.get(h)));
    let best = load.iter().filter(|(h, _)| Some(h.as_str()) != raw).filter_map(|(_, r)| speed(Some(r))).reduce(f64::max);
    matches!((mine, best), (Some(m), Some(b)) if m < SLOW_FACTOR * b)
}

/// gen3 `red_pressure`: each confirmed red bucketed by the load its confirm host was observed under.
pub fn red_pressure(d: &Value) -> BTreeMap<&'static str, Vec<String>> {
    let empty = Map::new();
    let obj = |k: &str| d.get(k).and_then(Value::as_object);
    let confirmed = obj("confirm_nodes");
    let raw = obj("module_nodes");
    let titled = confirmed.filter(|c| !c.is_empty()).or(raw).unwrap_or(&empty);
    let mut all: BTreeSet<&str> = titled.keys().map(String::as_str).collect();
    all.extend(raw.into_iter().flat_map(|r| r.keys().map(String::as_str)));
    let load = obj("node_load").unwrap_or(&empty);
    let mut out: BTreeMap<&'static str, Vec<String>> = [("quiet", vec![]), ("pressured", vec![]), ("unmeasured", vec![])].into();
    for test in d.get("red").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        let module = all.iter().filter(|m| test == **m || test.starts_with(&format!("{m}."))).max_by_key(|m| m.len());
        let host = module.and_then(|m| titled.get(*m)).and_then(Value::as_str);
        let quiet = host.and_then(|h| load.get(h)).filter(|r| r.is_object()).and_then(|r| r.get("quiet_cores")).filter(|q| q.is_number());
        let first = module.and_then(|m| raw.and_then(|r| r.get(*m))).and_then(Value::as_str);
        let bucket = if slow(load, host, if first != host { first } else { None }) {
            "pressured"
        } else {
            match quiet.and_then(Value::as_f64) {
                None => "unmeasured",
                Some(q) if q > 0.0 => "quiet",
                Some(_) => "pressured",
            }
        };
        out.entry(bucket).or_default().push(test.to_string());
    }
    out
}

/// gen3 `_incomplete`: 'incomplete keeper publication' when a field of the publication or its `main_order` is missing.
fn incomplete(d: &Value) -> bool {
    let lists_ok = ["red", "unread", "new"].iter().all(|k| names(d.get(*k)).is_some());
    let head_ok = is_sha(d.get("sha"))
        && is_sha(d.get("tree"))
        && d.get("by").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && timestamp(d.get("at"))
        && timestamp(d.get("published_at"))
        && ["whole", "suite", "green"].iter().all(|k| d.get(*k).is_some_and(Value::is_boolean))
        && d.get("modules").and_then(Value::as_i64).is_some_and(|m| m > 0)
        && d.get("modules").is_some_and(|m| m.is_i64() || m.is_u64());
    if !(lists_ok && head_ok) {
        return true;
    }
    let Some(order) = d.get("main_order").and_then(Value::as_object) else { return true };
    let frontier: Option<Vec<&str>> = order.get("frontier").and_then(Value::as_array).and_then(|f| f.iter().map(Value::as_str).collect());
    let Some(frontier) = frontier.filter(|f| !f.is_empty()) else { return true };
    order.get("version").and_then(Value::as_i64) != Some(1)
        || !order.get("version").is_some_and(|v| v.is_i64() || v.is_u64())
        || order.get("why").is_some_and(|w| !w.as_str().is_some_and(|s| !s.is_empty()))
        || !frontier.iter().all(|s| is_sha(Some(&json!(s))))
        || set(&frontier).len() != frontier.len()
        || !frontier.contains(&d["sha"].as_str().unwrap_or(""))
}

/// gen3 `_forked`: why a complete publication's judged ancestry is not one line, or None.
fn forked(d: &Value) -> Option<String> {
    let order = &d["main_order"];
    if let Some(why) = order.get("why").and_then(Value::as_str) {
        return Some(why.to_string());
    }
    (order["frontier"].as_array().map_or(0, Vec::len) != 1).then(|| "unrelated judged ancestry".into())
}

fn sorted(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    out.sort();
    out
}

/// gen3 `view`: a compact complete current fact; malformed input fails closed (UNKNOWN). `at` is the observation time of a
/// missing or malformed record; `main_tip`, when given and not the judged tip, makes the fact stale.
pub fn view(judged: Option<&Value>, at: Option<f64>, main_tip: Option<&str>) -> Map<String, Value> {
    let null = Value::Null;
    let d = judged.filter(|j| j.is_object()).unwrap_or(&null);
    let get = |k: &str| d.get(k).cloned().unwrap_or(Value::Null);
    let provenance = if d.get("incremental").is_some_and(|v| !v.is_null() && v != &json!(false)) {
        "incremental"
    } else if d.get("whole").is_some_and(|v| v == &json!(true)) {
        "whole"
    } else {
        "focused"
    };
    let mut row = json!({
        "tip": d.get("sha").and_then(Value::as_str).unwrap_or("?"),
        "at": ts(d.get("published_at")).map_or_else(|| json!(at.unwrap_or(0.0)), |t| json!(t)),
        "judged_at": get("at"), "published_at": get("published_at"), "tree": get("tree"), "by": get("by"),
        "whole": get("whole"), "suite": get("suite"), "modules": get("modules"), "provenance": provenance,
        "red": 0, "unread": 1, "new": 0, "colour": "UNKNOWN", "why": "incomplete keeper publication",
    });
    let row_map = |r: Value| r.as_object().cloned().unwrap_or_default();
    if let Some(tip) = main_tip.filter(|t| Some(*t) != d.get("sha").and_then(Value::as_str)) {
        row["main_tip"] = json!(tip);
        row["stale"] = json!(true);
        row["why"] = json!(format!("stale, judging {tip}"));
        return row_map(row);
    }
    if incomplete(d) {
        return row_map(row);
    }
    if let Some(why) = forked(d) {
        row["why"] = json!(why);
        return row_map(row);
    }
    let suspect: BTreeSet<String> = red_pressure(d).remove("pressured").unwrap_or_default().into_iter().collect();
    let unread = d["unread"].as_array().map_or(0, Vec::len);
    if unread > 0 || !suspect.is_empty() {
        let mut reasons = Vec::new();
        if unread > 0 {
            reasons.push(format!("{unread} module(s) unread"));
        }
        if !suspect.is_empty() {
            reasons.push(format!("{} red(s) confirmed only under load", suspect.len()));
        }
        row["reds"] = json!(sorted(&d["red"]));
        row["unproven"] = json!(suspect);
        row["why"] = json!(reasons.join("; "));
        return row_map(row);
    }
    row_map(complete(d, row))
}

/// gen3 `_complete`: `view`'s answer for a readable publication with nothing unread and no red confirmed only under load.
fn complete(d: &Value, mut row: Value) -> Value {
    let incremental = d.get("incremental").filter(|v| !v.is_null());
    if incremental.is_some_and(|p| !incremental_valid(p)) {
        row["why"] = json!("incomplete incremental provenance");
        return row;
    }
    let row_at = row["at"].as_f64().unwrap_or(0.0);
    if let Some(run) = d.get("red_run").filter(|r| !r.is_null()) {
        let ok = run.is_object() && ts(run.get("at")).is_some_and(|a| a <= row_at) && is_sha(run.get("tip"));
        if !ok {
            row["why"] = json!("invalid red-run publication clock");
            return row;
        }
    }
    let (green, whole, suite) = (d["green"] == json!(true), d["whole"] == json!(true), d["suite"] == json!(true));
    let red = d["red"].as_array().map_or(0, Vec::len);
    if green && (red > 0 || !whole || !suite) {
        row["why"] = json!("inconsistent whole-suite green provenance");
        return row;
    }
    row["red"] = json!(red);
    row["unread"] = json!(0);
    row["new"] = json!(d["new"].as_array().map_or(0, Vec::len));
    row["reds"] = json!(sorted(&d["red"]));
    if red > 0 {
        row["colour"] = json!("RED");
        row["why"] = Value::Null;
        let run = d.get("red_run").cloned().unwrap_or(json!({}));
        row["run_since"] = json!(ts(run.get("at")).filter(|s| *s <= row_at).unwrap_or(row_at));
        row["run_tip"] = if is_sha(run.get("tip")) { run["tip"].clone() } else { d["sha"].clone() };
    } else if whole && suite && green {
        if incremental.is_some() {
            row["colour"] = json!("PROVISIONAL");
            row["why"] = json!("incremental: no whole-suite run on this tip yet");
        } else {
            row["colour"] = json!("GREEN");
            row["why"] = Value::Null;
        }
    } else {
        row["unread"] = json!(1);
        row["why"] = json!("not a whole-suite green publication");
    }
    row
}
