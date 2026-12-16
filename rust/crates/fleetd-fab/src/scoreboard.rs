//! Scoreboard follow parsers and standing route-eligibility diagnostics (`a9f8e66946a0`, `84eb90995e6f`, `4c903bc2b4d8`).

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const DEFAULT_SEAT_UNKNOWN_MAX_SHARE: f64 = 0.5;
pub const DEFAULT_REATTACH_ATTEMPTS: usize = 2;
const MAX_REATTACH_ATTEMPTS: usize = 64;

/// Judge a `fleet seat list` / `fleet chat seats` roster (`a9f8e66946a0`, `ea4ae63891b4`).
pub fn seat_state_answer(stdout: &str, max_share: f64) -> Value {
    let (mut seats, mut pending) = (Vec::<(String, String)>::new(), None::<String>);
    for line in stdout.lines() {
        let trim_start = line.trim_start();
        if trim_start.to_ascii_lowercase().starts_with("unread:") { return json!({"status": "red", "reason": "stdout_unread", "detail": line.trim(), "total_seats": seats.len(), "unknown_seats": []}); }
        if line.len() != trim_start.len() {
            if let Some(state) = trim_start.strip_prefix("state:").and_then(|r| r.split_whitespace().next()) { seats.push((pending.take().unwrap_or_else(|| "?".into()), state.into())); }
            else { let parts: Vec<&str> = trim_start.split_whitespace().collect(); if parts.len() >= 3 && parts[2].starts_with('[') { pending = Some(parts[1].into()); } }
        } else if let Some((seat, rest)) = line.split_once("  ") {
            if !seat.is_empty() && !seat.chars().any(char::is_whitespace) {
                let mut cols = rest.split_whitespace();
                if let (Some(_), Some(state)) = (cols.next(), cols.next()) { seats.push((seat.into(), state.into())); }
            }
        }
    }
    if seats.is_empty() { return json!({"status": "red", "reason": "stdout_no_seat_state", "detail": stdout.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("(empty)"), "total_seats": 0, "unknown_seats": []}); }
    let unknown: Vec<String> = seats.iter().filter(|(_, s)| s.eq_ignore_ascii_case("unknown")).map(|(n, _)| n.clone()).collect();
    if unknown.is_empty() { return json!({"status": "ok", "reason": null, "note": null, "total_seats": seats.len(), "unknown_seats": []}); }
    let said = format!("{} of {} seats read Unknown: {}", unknown.len(), seats.len(), unknown.join(", "));
    if max_share.is_nan() || (unknown.len() as f64 / seats.len() as f64) > max_share { json!({"status": "red", "reason": "stdout_unknown", "detail": format!("{said} (share over {max_share})"), "total_seats": seats.len(), "unknown_seats": unknown}) }
    else { json!({"status": "ok", "reason": null, "note": said, "total_seats": seats.len(), "unknown_seats": unknown}) }
}

fn str_list(v: Option<&Value>) -> Vec<&str> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::trim).collect()).unwrap_or_default()
}

fn routes_natively(route: Option<&Value>, event: &str, seat: &str) -> bool {
    let Some(r) = route.and_then(Value::as_object) else { return false };
    let (ev, st) = (event.trim(), seat.trim());
    if ev.is_empty() || st.is_empty() || !str_list(r.get("events")).contains(&ev) { return false; }
    if let Some(list) = r.get("ops_pilots").and_then(Value::as_object).and_then(|m| m.get("hook")) {
        let listed = str_list(Some(list));
        return listed.contains(&"*") || listed.contains(&st);
    }
    if !str_list(r.get("ops")).contains(&"hook") { return false; }
    match r.get("pilots") {
        Some(Value::String(s)) => s.trim() == "*",
        other => { let p = str_list(other); p.contains(&"*") || p.contains(&st) }
    }
}

/// Standing after-writer twin floor + native route-eligibility diagnostic (`84eb90995e6f`, `4c903bc2b4d8`).
pub fn standing_diag(params: &Value) -> Value {
    let route = params.get("route").filter(|v| v.is_object());
    let after_evidence = params.get("after_evidence").cloned().unwrap_or_else(|| json!({}));
    let parents = params.get("parents_by_writer").and_then(Value::as_object);
    let patterns = params.get("writer_patterns").and_then(Value::as_object);
    let calls: Vec<Value> = params.get("calls").and_then(Value::as_array).map(|arr| arr.iter().map(|c| {
        let ev = c.get("event").and_then(Value::as_str).unwrap_or("");
        let base = c.get("base").and_then(Value::as_str).unwrap_or(ev);
        let seat = c.get("seat").and_then(Value::as_str).unwrap_or("");
        let ans = c.get("answer");
        let deferred = ans.and_then(|a| a.get("deferred").and_then(Value::as_bool)).unwrap_or(false)
            || ans.and_then(|a| a.get("data")).and_then(|d| d.get("deferred").and_then(Value::as_bool)).unwrap_or(false);
        let rust_terminal = ans.and_then(|a| a.get("ok").and_then(Value::as_bool)) == Some(true) && !deferred;
        let routed = routes_natively(route, base, seat);
        json!({"event": ev, "base": base, "seat": seat, "routed": routed, "rust_terminal": rust_terminal, "route_eligible": routed && rust_terminal, "after_ids": c.get("after_ids").cloned().unwrap_or_else(|| json!([]))})
    }).collect()).unwrap_or_default();
    let (mut eligible, mut why) = (BTreeSet::new(), Map::new());
    for wid in str_list(params.get("writer_ids")) {
        let pset = str_list(parents.and_then(|m| m.get(wid)));
        let mine: Vec<&Value> = calls.iter().filter(|c| str_list(c.get("after_ids")).contains(&wid) || c.get("base").and_then(Value::as_str).is_some_and(|b| pset.contains(&b))).collect();
        let elig = mine.iter().filter(|c| c["route_eligible"] == json!(true)).count();
        let reason: Option<&str> = if mine.is_empty() { Some("no contributing call") }
            else if elig == mine.len() { eligible.insert(wid.to_owned()); None }
            else if !mine.iter().all(|c| c["routed"] == json!(true)) { Some("a contributing call is not routed to fleetd-rs") }
            else { Some("a contributing call was handed back, refused or found no listener") };
        why.insert(wid.to_owned(), json!({"calls": mine.len(), "eligible": elig, "why": reason}));
    }
    let mut diag = BTreeMap::new();
    if let (Some(py_arr), Some(rs_arr)) = (params.get("py_end_paths").and_then(Value::as_array), params.get("rs_end_paths").and_then(Value::as_array)) {
        let (py_all, rs_all): (Vec<&str>, Vec<&str>) = (py_arr.iter().filter_map(Value::as_str).collect(), rs_arr.iter().filter_map(Value::as_str).collect());
        let matches = |path: &str, pat: &str| pat.strip_suffix('*').map_or_else(|| if pat.ends_with('/') { path.starts_with(pat) } else { path == pat }, |p| path.starts_with(p));
        for wid in &eligible {
            let pats = str_list(patterns.and_then(|m| m.get(wid)));
            if pats.is_empty() { continue; }
            let mut py_p: Vec<&str> = py_all.iter().copied().filter(|p| pats.iter().any(|pat| matches(p, pat))).collect();
            let mut rs_p: Vec<&str> = rs_all.iter().copied().filter(|p| pats.iter().any(|pat| matches(p, pat))).collect();
            py_p.sort_unstable(); py_p.dedup(); rs_p.sort_unstable(); rs_p.dedup();
            let missing: Vec<&str> = py_p.iter().copied().filter(|p| !rs_p.contains(p)).collect();
            let (status, reason) = if !missing.is_empty() { ("differing", "rust-arm-missing-paths") }
                else if py_p.is_empty() && rs_p.is_empty() { ("passed", "absent-on-both-arms") }
                else { ("passed", "rust-arm-covers-reference-paths") };
            diag.insert(wid.clone(), json!({"status": status, "reason": reason, "basis": "whole_run_endstate", "judge": "rust-alone", "twin_status": after_evidence.get(wid).cloned().unwrap_or(Value::Null), "reference_files": py_p, "rs_files": rs_p, "missing": missing}));
        }
    }
    json!({"after_evidence": after_evidence, "calls": calls, "route_eligible": {"route": route, "writers": eligible.into_iter().collect::<Vec<_>>(), "why": why, "diagnostic": diag}})
}

/// Gen3 6eb4b1f6a805 (`fabd/scoreboardfollow.py` `_board_run`): key each board job as `<run_key>-r<n>`,
/// re-attach on timeout up to `reattach_attempts` times (bounded by `1 + attempts`), and fail open keeping `prev_board`.
pub fn follow_reattach(params: &Value, default_reattach: usize) -> Value {
    let sha = params.get("sha").and_then(Value::as_str).unwrap_or("");
    let prev_board = params.get("prev_board").cloned().unwrap_or(Value::Null);
    let run_index = params.get("run_index").and_then(Value::as_u64).unwrap_or(1).max(1);
    let timeout_s = params.get("timeout_s").and_then(Value::as_u64).unwrap_or(900);
    let reattach = params
        .get("reattach_attempts")
        .and_then(Value::as_u64)
        .map_or(default_reattach, |n| usize::try_from(n).unwrap_or(usize::MAX))
        .min(MAX_REATTACH_ATTEMPTS);
    let run_key = params.get("run_key").and_then(Value::as_str).filter(|s| !s.is_empty());
    let base: Vec<String> = params.get("argv").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
    let (argv, job_key) = match run_key {
        Some(k) => {
            let jk = format!("{k}-r{run_index}");
            let cut = base.iter().position(|a| a == "--").unwrap_or(base.len());
            let mut out = Vec::with_capacity(base.len() + 2);
            out.extend_from_slice(&base[..cut]);
            out.push("--key".into());
            out.push(jk.clone());
            out.extend_from_slice(&base[cut..]);
            (out, Some(jk))
        }
        None => (base, None),
    };
    let max_attempts = 1usize.saturating_add(if job_key.is_some() { reattach } else { 0 });
    let steps = params.get("steps").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let (mut calls, mut logs) = (Vec::new(), Vec::new());
    let mut error: Option<String> = None;
    let mut doc: Option<Value> = None;
    let mut job_id: Option<String> = None;
    for attempt in 1..=max_attempts {
        calls.push(json!(argv));
        let step = steps.get(attempt - 1);
        match step.and_then(|s| s.get("kind")).and_then(Value::as_str).unwrap_or("timeout") {
            "timeout" => {
                if attempt < max_attempts {
                    if let Some(ref jk) = job_key {
                        logs.push(format!("board job {jk} still running past {timeout_s}s; re-attaching by its key (attempt {} of {max_attempts})", attempt + 1));
                    }
                } else {
                    error = Some(match job_key {
                        Some(ref jk) => format!("scoreboard job timed out after {timeout_s}s on each of {max_attempts} attempt(s) of key {jk}"),
                        None => format!("scoreboard job timed out after {timeout_s}s"),
                    });
                }
            }
            "done" => {
                let rc = step.and_then(|s| s.get("rc")).and_then(Value::as_i64).unwrap_or(0);
                if rc != 0 { error = Some(format!("scoreboard job exited {rc}")); }
                else {
                    let cand = step.and_then(|s| s.get("doc")).cloned();
                    let ok_sha = cand.as_ref().and_then(|d| d.get("main_sha")).and_then(Value::as_str) == Some(sha);
                    if ok_sha { doc = cand; job_id = step.and_then(|s| s.get("job_id")).and_then(Value::as_str).map(str::to_owned); }
                    else { error = Some(format!("scoreboard main_sha mismatch for {sha}")); }
                }
                break;
            }
            other => { error = Some(step.and_then(|s| s.get("detail")).and_then(Value::as_str).unwrap_or(other).to_owned()); break; }
        }
    }
    let published = error.is_none() && doc.is_some();
    json!({"status": if published { "published" } else { "failed" }, "published": published, "board": if published { doc.unwrap() } else { prev_board }, "job_id": job_id, "job_key": job_key, "calls": calls, "attempts": calls.len(), "logs": logs, "reason": error})
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn follow_reattach_huge_attempts_does_not_overflow_or_oom() {
        let res = follow_reattach(
            &json!({
                "sha": "abc123",
                "run_key": "board-k",
                "reattach_attempts": u64::MAX,
                "argv": ["fab", "run", "--", "true"],
                "steps": []
            }),
            DEFAULT_REATTACH_ATTEMPTS,
        );
        assert_eq!(res["status"], json!("failed"));
        let attempts = res["attempts"].as_u64().expect("attempts");
        assert!((1..=65).contains(&attempts));
    }

    #[test]
    fn seat_state_answer_nan_max_share_fails_closed() {
        let res = seat_state_answer("seat-a  agent  Unknown\n", f64::NAN);
        assert_eq!(res["status"], json!("red"));
        assert_eq!(res["reason"], json!("stdout_unknown"));
    }
}
