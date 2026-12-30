//! fabd already stamps every point a job passes; this reads them back for a window, across every submitter the caller
//! may read:
//!
//!   submitted_at  the job record's `created_ms`: fabd accepted it (its queue entry)
//!   admitted_at   its first attempt's `started_ms`: fabd placed it on a node and dispatched it
//!   started_at    that attempt's `running_ms` (RUNNING_MS_KEY): the engine's first sight of it running
//!   finished_at   the job record's `finished_ms`
//!   wait_s        started_at - submitted_at (admitted_at where it has not started): what the client's
//!   "node admission acquired" line waited for
//!   launch_wait   what that attempt then waited for before its command started (a source ship's turn), when it did
//!
//! A row that has not started also says where it stands (`place`, "1 of 2", in submit order) and how long a job of its
//! priority waited in this window (`about_min`, whole minutes; null when none started). Both are new keys: the reason
//! the job waited on is untouched.

use crate::store::{AttemptRecord, JobRecord, StoreSnapshot};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const TERMINAL: [&str; 3] = ["SUCCEEDED", "FAILED", "CANCELLED"];
/// The attempt extra the engine stamps when it first sees the attempt running (`JobEngine::register_launch`).
pub const RUNNING_MS_KEY: &str = "running_ms";
/// In an answer cut by the store's load bound: the epoch second since which every FINISHED job is in it, every
/// unfinished one whatever its age (`StoreSnapshot::finished_held_since_ms`). Absent when the answer holds all it was
/// asked for.
pub const HELD_SINCE_KEY: &str = "held_since";
pub const HELD_WHERE_KEY: &str = "held_where";
const MS_PER_S: f64 = 1000.0;

fn epoch_s(ms: u64) -> Option<f64> {
    (ms > 0).then(|| ms as f64 / MS_PER_S)
}

fn round_ms(s: f64) -> f64 {
    (s * MS_PER_S).round() / MS_PER_S
}

/// One row per job `readable` lets the caller read, submitted in [since_s, until_s), in submit order.
pub fn rows(snap: &StoreSnapshot, readable: impl Fn(&JobRecord) -> bool, since_s: u64, until_s: u64) -> Vec<Value> {
    let (since_ms, until_ms) = (since_s.saturating_mul(1000), until_s.saturating_mul(1000));
    let mut window: Vec<&JobRecord> = snap.jobs.values()
        .filter(|j| j.created_ms >= since_ms && j.created_ms < until_ms && readable(j))
        .collect();
    window.sort_by(|a, b| a.created_ms.cmp(&b.created_ms).then_with(|| a.job_id.cmp(&b.job_id)));
    let ids: BTreeSet<&str> = window.iter().map(|j| j.job_id.as_str()).collect();
    let mut first: BTreeMap<&str, &AttemptRecord> = BTreeMap::new();
    for att in snap.attempts.values().filter(|a| ids.contains(a.job_id.as_str())) {
        let slot = first.entry(att.job_id.as_str()).or_insert(att);
        if (att.attempt_num, att.started_ms) < (slot.attempt_num, slot.started_ms) {
            *slot = att;
        }
    }
    let mut out: Vec<Value> = window.into_iter().map(|job| {
        let att = first.get(job.job_id.as_str());
        let submitted = job.created_ms as f64 / MS_PER_S;
        let admitted = att.and_then(|a| epoch_s(a.started_ms));
        let started = att.and_then(|a| a.extra.get(RUNNING_MS_KEY)).and_then(Value::as_u64).and_then(epoch_s);
        let begun = started.or(admitted);
        let mut row = json!({
            "job_id": job.job_id, "project_id": job.project, "repo_id": job.repo,
            "kind": job.extra.get("kind").cloned().unwrap_or(Value::Null), "state": job.state,
            "priority": job.priority, "submitted_by": job.submitted_by, "node": job.assigned_host,
            "serves": job.extra.get("serves"),
            "attempts": job.attempt_count, "submitted_at": submitted, "admitted_at": admitted, "started_at": started,
            "finished_at": job.finished_ms.and_then(epoch_s), "exit_code": job.exit_code,
            "wait_s": begun.map(|b| round_ms((b - submitted).max(0.0))),
        });
        if let Some(why) = job.extra.get(crate::pass_overs::WAITED_ON_KEY) { row[crate::pass_overs::WAITED_ON_KEY] = why.clone(); }
        if let Some(wait) = att.and_then(|a| a.extra.get(crate::engine::LAUNCH_WAIT_KEY)) { row[crate::engine::LAUNCH_WAIT_KEY] = wait.clone(); }
        row
    }).collect();
    let waiting = out.iter().filter(|r| started(r).is_none() && !terminal(r)).count();
    let mut waits_by_priority: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for row in out.iter().filter(|r| started(r).is_some()) {
        waits_by_priority.entry(row["priority"].as_str().unwrap_or_default().to_owned()).or_default()
            .push(row["wait_s"].as_f64().unwrap_or(0.0));
    }
    let mut place = 0;
    for row in out.iter_mut() {
        if started(row).is_some() || terminal(row) { continue; }
        place += 1;
        row["place"] = json!(format!("{place} of {waiting}"));
        let key = row["priority"].as_str().unwrap_or_default().to_owned();
        let about = waits_by_priority.get(&key).map(|w| (percentile(w, 50.0) / 60.0).ceil() as u64);
        row["about_min"] = json!(about);
    }
    out
}

/// A row whose job started: it has a wait to read, so it is no longer waiting.
fn started(row: &Value) -> Option<&Value> {
    row["wait_s"].as_f64().is_some().then_some(row)
}

/// A row whose job ended in one of the [TERMINAL] states.
fn terminal(row: &Value) -> bool {
    row["state"].as_str().is_some_and(|s| TERMINAL.contains(&s))
}

/// Nearest-rank percentile of a non-empty list: p50 of [1, 2, 3, 4] is 2, p95 of twenty values the 19th.
pub fn percentile(values: &[f64], pct: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    let rank = (pct / 100.0 * ordered.len() as f64).ceil() as usize;
    ordered[rank.saturating_sub(1).min(ordered.len() - 1)]
}

/// {priority: {jobs, started, unstarted, unstarted_oldest_s, wait_p50_s, wait_p95_s, wait_max_s}}; `now_s` is the
/// moment an unstarted job's age is read at (the earlier of now and the window's end).
pub fn summary(window_rows: &[Value], now_s: f64) -> Value {
    let mut slots: BTreeMap<String, (u64, Vec<f64>, Vec<f64>)> = BTreeMap::new();
    for row in window_rows {
        let slot = slots.entry(row["priority"].as_str().unwrap_or_default().to_owned()).or_default();
        slot.0 += 1;
        let terminal = row["state"].as_str().is_some_and(|s| TERMINAL.contains(&s));
        match row["wait_s"].as_f64() {
            Some(wait) => slot.1.push(wait),
            None if !terminal => slot.2.push((now_s - row["submitted_at"].as_f64().unwrap_or(now_s)).max(0.0)),
            None => {}
        }
    }
    let mut out = Map::new();
    for (priority, (jobs, waits, unstarted)) in slots {
        let max = |v: &[f64]| v.iter().copied().reduce(f64::max);
        out.insert(priority, json!({
            "jobs": jobs, "started": waits.len(), "unstarted": unstarted.len(),
            "unstarted_oldest_s": max(&unstarted),
            "wait_p50_s": (!waits.is_empty()).then(|| percentile(&waits, 50.0)),
            "wait_p95_s": (!waits.is_empty()).then(|| percentile(&waits, 95.0)),
            "wait_max_s": max(&waits),
        }));
    }
    Value::Object(out)
}

/// The `status.read` waits document: the window, its rows, the summary by priority, and what the jobs that ended in it
/// held, used and left idle by kind (crate::job_kinds::by_kind) and used outside their view
/// (crate::job_view::by_path).
pub fn read(snap: &StoreSnapshot, readable: impl Fn(&JobRecord) -> bool, since_s: u64, until_s: u64, now_s: f64) -> Value {
    let window_rows = rows(snap, &readable, since_s, until_s);
    let summary = summary(&window_rows, now_s.min(until_s as f64));
    let by_kind = crate::job_kinds::by_kind(snap.jobs.values().filter(|j| readable(j)), since_s.saturating_mul(1000), until_s.saturating_mul(1000));
    let outside = crate::job_view::by_path(snap.jobs.values().filter(|j| readable(j)), since_s.saturating_mul(1000), until_s.saturating_mul(1000));
    let mut doc = json!({ "since": since_s, "until": until_s, "window_s": until_s.saturating_sub(since_s), "rows": window_rows, "summary": summary, "by_kind": by_kind, "outside_view": outside });
    if let Some(held) = snap.finished_held_since_ms.filter(|ms| since_s.saturating_mul(1000) < *ms) {
        doc[HELD_SINCE_KEY] = json!(held as f64 / MS_PER_S);
    }
    doc
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn read_inverted_window_does_not_underflow() {
        let snap = StoreSnapshot::new("test-domain", 1, "test-writer".to_owned());
        let doc = read(&snap, |_| true, 200, 100, 200.0);
        assert_eq!(doc["window_s"], json!(0));
    }
}
