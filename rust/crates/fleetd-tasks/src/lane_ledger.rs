//! UNKNOWN IS NOT ZERO (the board's standing rule): a row the census could not read is `running UNKNOWN`, counted as
//! neither running nor shell; a shell whose owner a search could not prove is `shell ownership UNKNOWN`, while a young
//! shell a whole search left unattributed is PENDING and keeps the head exact (never `at least`); a process table that did
//! not read is `shells UNKNOWN (<why>)`, never a confident zero.

use crate::record::Row;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFate {
    /// A lane's own live shell: it belongs to a live subagent the fold already counts.
    Lane,
    /// The session's own background shell (its command, not an agent's): listed beside `N running`, never counted.
    Own,
    /// No search could prove an owner: UNKNOWN, never silently shell or lane.
    Unproven,
    /// No owner proved, but the search read whole: a young shell its starter's record has not named yet.
    Pending,
}

pub fn classify(owner: Option<&Path>, unproven: bool) -> ShellFate {
    match owner {
        None if unproven => ShellFate::Unproven,
        None => ShellFate::Pending,
        Some(p) if p.as_os_str().is_empty() => ShellFate::Own,
        Some(_) => ShellFate::Lane,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shell {
    pub id: String,
    pub pids: Vec<i64>,
    pub started: Option<f64>,
    pub work: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionShells {
    pub own: Vec<Shell>,
    pub unknown: Vec<Shell>,
    pub pending: Vec<Shell>,
    /// Why the process table did not read; when set, the whole shell section is UNKNOWN naming this.
    pub why: Option<String>,
    pub own_work: i64,
}

impl SessionShells {
    /// A read whose source did not read: UNKNOWN naming why, never an empty (zero) reading.
    pub fn unread(why: impl Into<String>) -> SessionShells {
        SessionShells { why: Some(why.into()), ..SessionShells::default() }
    }
}

fn running_of(row: &Row) -> Option<bool> {
    row.get("running").and_then(Value::as_bool)
}

pub fn on_main(row: &Row) -> Option<bool> {
    match row.get("state").and_then(Value::as_str) {
        Some(state) if state == crate::lane_census::LANDED => Some(true),
        Some(state) if state == crate::lane_census::ENDED => Some(false),
        _ => None,
    }
}

fn shells_of(row: &Row) -> &[Value] {
    row.get("shells").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

pub fn holding(rows: &[Row]) -> Vec<&Row> {
    rows.iter().filter(|r| running_of(r) == Some(false) && !shells_of(r).is_empty()).collect()
}

/// This read's `N running`: the rows in a turn plus, on a full read, the ended ones holding a live shell — the one fold's number.
pub fn running_total(rows: &[Row], shells: Option<&SessionShells>) -> i64 {
    let held = shells.filter(|s| s.why.is_none()).map_or(0, |_| holding(rows).len());
    let running = rows.iter().filter(|r| running_of(r) == Some(true)).count();
    (running + held) as i64
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

pub fn counts(rows: &[Row], shells: Option<&SessionShells>) -> String {
    let running = rows.iter().filter(|r| running_of(r) == Some(true)).count();
    let unread = rows.iter().filter(|r| running_of(r).is_none()).count();
    let folded = rows.iter().filter(|r| r.get("superseded_by").is_some_and(crate::verbs::truthy)).count();
    let lanes = rows.len() - folded;
    let held = shells.filter(|s| s.why.is_none()).map_or_else(Vec::new, |_| holding(rows));
    let total = (running + held.len()) as i64;
    let mut parts = vec![
        format!("{lanes} lane{}", plural(lanes)),
        if shells.is_some_and(|s| !s.unknown.is_empty()) { format!("at least {total} running") } else { format!("{total} running") },
    ];
    let others = rows.iter().filter(|r| running_of(r) == Some(true) && r.get("lane") == Some(&Value::Bool(false))).count();
    if others > 0 {
        parts.push(format!("{others} of them {} no lane (a reviewer or reader holding a slot)", if others == 1 { "is" } else { "are" }));
    }
    if folded > 0 {
        parts.push(format!("{folded} re-spawned (an earlier finished agent on a lane's branch, not counted again)"));
    }
    if unread > 0 {
        parts.push(format!("{unread} running UNKNOWN"));
    }
    if let Some(s) = shells {
        match &s.why {
            Some(why) => parts.push(format!("shells UNKNOWN ({why})")),
            None => {
                if !held.is_empty() {
                    let n: usize = held.iter().map(|r| shells_of(r).len()).sum();
                    parts.push(format!("{} of them ended holding {n} shell{} (the harness holds each such agent live; {running} in a turn)", held.len(), plural(n)));
                }
                if !s.unknown.is_empty() {
                    parts.push(format!("shell ownership UNKNOWN ({} background shells)", s.unknown.len()));
                }
                if !s.own.is_empty() {
                    let work = if s.own_work > 0 { format!(" ({} working)", s.own_work) } else { String::new() };
                    parts.push(format!("{} background shell{}, not lanes{work}", s.own.len(), plural(s.own.len())));
                }
            }
        }
    }
    parts.join(", ")
}

/// The shell LISTING (`fleet q lanes --json`'s `session_shells`): the session's own, unproven and pending shells, kept whole so an operator sees them even though none is counted.
pub fn shells_json(shells: &SessionShells, now: f64) -> Value {
    let mut doc = json!({ "own": shells_list(&shells.own, now, true), "why": shells.why });
    if shells.why.is_none() {
        if let Some(m) = doc.as_object_mut() {
            m.insert("unknown".into(), shells_list(&shells.unknown, now, false));
            m.insert("pending".into(), shells_list(&shells.pending, now, false));
            m.insert("own_work".into(), json!(shells.own_work));
        }
    }
    doc
}

fn shells_list(shells: &[Shell], now: f64, own: bool) -> Value {
    Value::Array(shells.iter().map(|s| shell_json(s, now, own)).collect())
}

fn shell_json(shell: &Shell, now: f64, own: bool) -> Value {
    let mut doc = json!({
        "id": shell.id,
        "pids": shell.pids,
        "started": shell.started,
        "age_s": shell.started.map(|at| (now - at).max(0.0) as i64),
    });
    if own {
        if let Some(m) = doc.as_object_mut() {
            m.insert("work".into(), json!(shell.work));
        }
    }
    doc
}

#[derive(Debug, Clone, PartialEq)]
pub struct Readers {
    pub lanes: Option<i64>,
    pub fold: Option<i64>,
    pub memo: Option<i64>,
    pub memo_age_s: Option<i64>,
    pub agree: bool,
    /// The loud line naming each reader's number, or None when every reader that read agrees.
    pub says: Option<String>,
}

/// The readers check: `fold` is the spawn door's count, `memo` the board's slots memo `(running, at)` where `at` is the memo's epoch stamp.
pub fn readers(seat: &str, total: Option<i64>, fold: Option<i64>, memo: Option<(i64, f64)>, now: f64) -> Readers {
    let memo_running = memo.map(|(running, _)| running);
    let memo_age_s = memo.map(|(_, at)| (now - at) as i64);
    let agent_total = total;
    let known: std::collections::BTreeSet<i64> = [agent_total, fold, memo_running].into_iter().flatten().collect();
    let agree = known.len() == 1 && agent_total.is_some() && fold.is_some() && memo_running.is_some();
    let says = if agree {
        None
    } else {
        Some(format!(
            "READERS DISAGREE on {seat}'s live subagents: q lanes {}, the fold (spawn door) {}, the board's slots memo {}{}",
            opt_word(agent_total),
            opt_word(fold),
            opt_word(memo_running),
            memo_age_s.map_or_else(String::new, |age| format!(" ({age}s old)"))
        ))
    };
    Readers { lanes: total, fold, memo: memo_running, memo_age_s, agree, says }
}

fn opt_word(n: Option<i64>) -> String {
    n.map_or_else(|| "UNKNOWN".to_string(), |n| n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn row(pairs: &[(&str, Value)]) -> Row {
        let mut m = Map::new();
        for (k, v) in pairs {
            m.insert((*k).to_string(), v.clone());
        }
        m
    }

    fn shell(id: &str, work: bool) -> Shell {
        Shell {
            id: id.to_string(),
            pids: vec![1],
            started: Some(100.0),
            work,
        }
    }

    #[test]
    fn a_shell_is_classified_in_one_place_by_the_owner_its_search_proved() {
        assert_eq!(classify(None, true), ShellFate::Unproven);
        assert_eq!(classify(None, false), ShellFate::Pending);
        assert_eq!(classify(Some(Path::new("")), false), ShellFate::Own);
        assert_eq!(classify(Some(Path::new("/s/agent-x.jsonl")), false), ShellFate::Lane);
    }

    #[test]
    fn own_work_shells_are_listed_beside_running_never_counted_in_it() {
        let rows = vec![
            row(&[("running", Value::Bool(true))]),
            row(&[("running", Value::Bool(true))]),
        ];
        let shells = SessionShells {
            own: vec![shell("bwork001", true), shell("bwait001", false)],
            own_work: 1,
            ..SessionShells::default()
        };
        // N running counts the two rows only, never + own_work.
        assert_eq!(running_total(&rows, Some(&shells)), 2);
        let head = counts(&rows, Some(&shells));
        assert!(head.contains("2 running"), "{head}");
        assert!(!head.contains("3 running"), "an own shell counted as a lane: {head}");
        assert!(head.contains("2 background shells, not lanes (1 working)"), "{head}");
        assert!(!head.contains("the session itself holds"), "{head}");
    }

    #[test]
    fn an_unread_source_reads_unknown_naming_why_never_a_confident_zero() {
        let rows = vec![row(&[("running", Value::Null)])];
        let shells = SessionShells::unread("the process table did not read (proc gone)");
        let head = counts(&rows, Some(&shells));
        assert!(head.contains("shells UNKNOWN (the process table did not read (proc gone))"), "{head}");
        assert!(head.contains("1 running UNKNOWN"), "an unread row must read UNKNOWN, not a shell or a zero: {head}");
        assert!(!head.contains("at least"), "an unread process table is shells UNKNOWN, never a lower bound: {head}");
        // An unproven shell (its search could not read) is UNKNOWN ownership, and the running number is a lower bound.
        let shells = SessionShells {
            unknown: vec![shell("bunproven1", false)],
            ..SessionShells::default()
        };
        let head = counts(&rows, Some(&shells));
        assert!(head.contains("at least"), "{head}");
        assert!(head.contains("shell ownership UNKNOWN (1 background shells)"), "{head}");
    }

    #[test]
    fn a_pending_shell_is_listed_and_keeps_the_head_exact_never_unknown() {
        let rows = vec![
            row(&[("running", Value::Bool(true))]),
            row(&[("running", Value::Bool(true))]),
            row(&[("running", Value::Bool(true))]),
        ];
        let shells = SessionShells {
            own: vec![shell("bwork001", true)],
            pending: vec![shell("bfore0001", false)],
            own_work: 1,
            ..SessionShells::default()
        };
        assert_eq!(running_total(&rows, Some(&shells)), 3, "a pending shell is not counted in running");
        let head = counts(&rows, Some(&shells));
        assert!(!head.contains("at least"), "a pending shell makes the head a lower bound: {head}");
        assert!(!head.contains("UNKNOWN"), "a pending shell reads UNKNOWN: {head}");
        assert!(head.contains("3 running"), "{head}");
        assert!(head.contains("1 background shell, not lanes"), "{head}");
        assert!(!head.contains("shell ownership UNKNOWN"), "{head}");
        // It is still LISTED, under `pending`, and the listing carries no `work` key (only the session's own shells do).
        let listed = shells_json(&shells, 160.0);
        assert_eq!(listed["pending"][0]["id"], json!("bfore0001"));
        assert!(listed["pending"][0].get("work").is_none(), "{listed}");
        assert_eq!(listed["own"][0]["work"], json!(true));
    }

    #[test]
    fn an_ended_lane_holding_a_live_shell_is_counted_live_and_shown_as_such() {
        let live_shells = json!([{"id": "beyyg2zaw", "pids": [545642], "started": 0.0}]);
        let rows = vec![
            row(&[("running", Value::Bool(true)), ("lane", Value::Bool(true))]),
            row(&[("running", Value::Bool(false)), ("lane", Value::Bool(true))]),
            row(&[("running", Value::Bool(false)), ("lane", Value::Bool(true)), ("shells", live_shells.clone())]),
            row(&[("running", Value::Bool(false)), ("lane", Value::Bool(true)), ("shells", live_shells)]),
        ];
        let shells = SessionShells::default();
        assert_eq!(holding(&rows).len(), 2, "two ended lanes still hold a live shell");
        assert_eq!(running_total(&rows, Some(&shells)), 3, "1 in a turn + 2 held by a shell = the one fold's number");
        let head = counts(&rows, Some(&shells));
        assert!(head.contains("3 running"), "{head}");
        assert!(!head.contains("1 running"), "the held lanes were dropped from the count: {head}");
        assert!(head.contains("2 of them ended holding 2 shells (the harness holds each such agent live; 1 in a turn)"), "{head}");
        // A light read (no shells) never counts a held lane: only a full read folds them in.
        assert_eq!(running_total(&rows, None), 1);
    }

    #[test]
    fn the_shell_listing_is_priors_shape_own_work_only_on_the_sessions_own() {
        let shells = SessionShells {
            own: vec![shell("bwork001", true)],
            unknown: vec![shell("bunproven1", false)],
            pending: vec![shell("bfore0001", false)],
            own_work: 1,
            ..SessionShells::default()
        };
        let listed = shells_json(&shells, 160.0);
        assert_eq!(listed["own"][0]["age_s"], json!(60), "age_s is whole seconds, as prior's int(now - started): {listed}");
        assert!(listed["unknown"][0].get("work").is_none(), "an unproven shell carries no work key: {listed}");
        assert!(listed["pending"][0].get("work").is_none(), "a pending shell carries no work key: {listed}");
        let unread = shells_json(&SessionShells::unread("the process table did not read (proc gone)"), 160.0);
        assert_eq!(unread["own"], json!([]));
        assert_eq!(unread["why"], json!("the process table did not read (proc gone)"));
        assert!(unread.get("unknown").is_none() && unread.get("pending").is_none() && unread.get("own_work").is_none(), "{unread}");
    }

    #[test]
    fn the_readers_check_agrees_on_the_agents_only_total_never_on_own_work() {
        // Three subagents; the board's memo and the fold both say 3; two own shells are listed but never counted.
        let rows = vec![
            row(&[("running", Value::Bool(true))]),
            row(&[("running", Value::Bool(true))]),
            row(&[("running", Value::Bool(true))]),
        ];
        let shells = SessionShells {
            own: vec![shell("bw1", true), shell("bw2", true)],
            own_work: 2,
            ..SessionShells::default()
        };
        let total = running_total(&rows, Some(&shells));
        assert_eq!(total, 3);
        let r = readers("lead", Some(total), Some(3), Some((3, 100.0)), 160.0);
        assert!(r.agree, "{r:?}");
        assert_eq!(r.says, None);
        assert_eq!(r.memo_age_s, Some(60));
        // A fold that disagrees names every reader's number; own_work never enters the agent side.
        let bad = readers("lead", Some(total), Some(5), Some((3, 100.0)), 160.0);
        assert!(!bad.agree, "{bad:?}");
        assert!(bad.says.unwrap().contains("q lanes 3, the fold (spawn door) 5, the board's slots memo 3 (60s old)"));
        // A reader that did not read is UNKNOWN, never agreed with.
        let unknown = readers("lead", None, Some(3), Some((3, 100.0)), 160.0);
        assert!(!unknown.agree, "{unknown:?}");
        assert!(unknown.says.unwrap().contains("q lanes UNKNOWN"));
    }
}
