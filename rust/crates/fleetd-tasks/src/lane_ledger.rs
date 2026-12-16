//! The lane ledger's count and listing: `fleet q lanes`'s head line, as gen3 answers it (fleetd/hooks/laneledger.py
//! `holding`, `running_total`, `_counts`). One row per live subagent (a LANE); beside them, a session's own background
//! shells. A shell is LISTED, never counted in `N running` — a shell is no subagent and fills no seat cap (gen3
//! 9ab1674f8640, task/13236, reversing b8fc04b46f, which had counted a seat's own work shells in `running`).
//!
//! This module owns that distinction in ONE named place ([`classify`]): every reader that asks "is this process a lane or
//! a shell" asks it here. The per-seat transcript walk (gen3 `Ledger.seat_rows`, the light read) is [`crate::lane_census`].
//! This file stays the counting half those readers call, and the half gen3's hotfix changed.
//!
//! What the caller of [`classify`] still owes from gen3 `_shells_for` (task/13507, the walk): drop a shell older than the
//! session's live harness (`subagents.harness_started`; an orphan of a gone process), sort each shell's `pids`, fill
//! `work`/`own_work` from `own_work_fn` for the session's own shells only, and pass `unproven` = "the search could not
//! read this id" — never "no start was found", which is PENDING.
//!
//! UNKNOWN IS NOT ZERO (the board's standing rule): a row the census could not read is `running UNKNOWN`, counted as
//! neither running nor shell; a shell whose owner a search could not prove is `shell ownership UNKNOWN`, while a young
//! shell a whole search left unattributed is PENDING and keeps the head exact (never `at least`); a process table that did
//! not read is `shells UNKNOWN (<why>)`, never a confident zero.

use crate::record::Row;
use serde_json::{json, Value};
use std::path::Path;

/// What a live background process IS on the board, decided in one place (gen3 9ab1674f8640: `shell_owners` results, read
/// by `_shells_for`). A shell owned by an agent's transcript is that LANE's shell (listed on its row, never counted
/// separately); the session's OWN shell is a SHELL (listed beside the count, never counted in it); one whose owner no
/// search could prove is UNPROVEN — UNKNOWN; one too young to attribute, searched whole with no start found, is PENDING —
/// no ended agent's, never UNKNOWN (gen3 `_shells_for`: `owner is None` splits on the search's own unproven list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFate {
    /// A lane's own live shell: it belongs to a live subagent the fold already counts.
    Lane,
    /// The session's own background shell (its command, not an agent's): listed beside `N running`, never counted.
    Own,
    /// No search could prove an owner: UNKNOWN, never silently shell or lane.
    Unproven,
    /// No owner proved, but the search read whole: a young shell its starter's record has not named yet. The harness writes
    /// a shell's start before its starter can end, so its starter (if any) is in a turn and already counted: PENDING makes
    /// no count UNKNOWN (gen3 `_shells_for`; `subagents.shell_owners` says the same of a young shell, subagents.py:763-765).
    Pending,
}

/// Classify one live shell by the owner its search proved (gen3 `shell_owners`): the transcript path that started it (a
/// lane's), an empty path (the session's own), or `None` (not proven, split by the search's own verdict). `unproven` is
/// whether the id is in `shell_owners`' second list (a search that could not read); a `None` owner not in that list is
/// PENDING, never UNKNOWN (gen3 `_shells_for`: `unknown if shell_id in unproven else pending`). This is the ONE place the
/// lane-or-shell question is answered (gen3 9ab1674f8640); a caller that needs a new case argues with this function, not
/// with a copied pattern.
pub fn classify(owner: Option<&Path>, unproven: bool) -> ShellFate {
    match owner {
        None if unproven => ShellFate::Unproven,
        None => ShellFate::Pending,
        Some(p) if p.as_os_str().is_empty() => ShellFate::Own,
        Some(_) => ShellFate::Lane,
    }
}

/// One live background shell of a session (gen3 `held_shells`'s shell dict).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shell {
    pub id: String,
    pub pids: Vec<i64>,
    pub started: Option<f64>,
    /// Whether it holds the session's own live WORK (gen3 `own_work_fn`): a `fleet chat wait` beacon is not work. Only the
    /// session's own shells carry this.
    pub work: bool,
}

/// A session's shells as a full read recorded them (gen3 `Ledger.session_shells[sess]`): its own working and non-working
/// shells, the unproven, the young pending, how many of its own are working, and why the process table did not read if it
/// did not.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionShells {
    pub own: Vec<Shell>,
    pub unknown: Vec<Shell>,
    pub pending: Vec<Shell>,
    /// Why the process table did not read; when set, the whole shell section is UNKNOWN naming this.
    pub why: Option<String>,
    /// How many of `own` are working (gen3 `own_work`): listed beside the count, never counted in it.
    pub own_work: i64,
}

impl SessionShells {
    /// A read whose source did not read: UNKNOWN naming why, never an empty (zero) reading.
    pub fn unread(why: impl Into<String>) -> SessionShells {
        SessionShells { why: Some(why.into()), ..SessionShells::default() }
    }
}

/// A row's `running` (gen3 `r.get("running") is True/False/None`): `Some(true)` in a turn, `Some(false)` ended,
/// `None` when the census could not read it (absent or null) — never guessed into either bucket.
fn running_of(row: &Row) -> Option<bool> {
    row.get("running").and_then(Value::as_bool)
}

/// A row's land outcome, read from what the branch-first read PROVED (task/13528's ancestry grading): `Some(true)` only
/// when the row's own state is the proved ancestor, `Some(false)` only when every readable trunk proved the opposite
/// (gen3's ENDED), and `None` when no read graded it. A row whose land half never read is UNKNOWN, never `false` by
/// absence: the two are different answers and this keeps them apart.
pub fn on_main(row: &Row) -> Option<bool> {
    match row.get("state").and_then(Value::as_str) {
        Some(state) if state == crate::lane_census::LANDED => Some(true),
        Some(state) if state == crate::lane_census::ENDED => Some(false),
        _ => None,
    }
}

/// The live shells a lane row holds (gen3 `row.get("shells")`), empty when it holds none.
fn shells_of(row: &Row) -> &[Value] {
    row.get("shells").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Lanes the census read as ended that still hold live shells: the harness counts each such agent live (gen3 `holding`).
pub fn holding(rows: &[Row]) -> Vec<&Row> {
    rows.iter().filter(|r| running_of(r) == Some(false) && !shells_of(r).is_empty()).collect()
}

/// This read's `N running`: the rows in a turn plus, on a full read, the ended ones holding a live shell — the one fold's
/// number. The session's own background shells are LISTED beside it, never counted: a shell is no subagent and fills no
/// seat cap (gen3 9ab1674f8640 `running_total`, task/13236).
pub fn running_total(rows: &[Row], shells: Option<&SessionShells>) -> i64 {
    let held = shells.filter(|s| s.why.is_none()).map_or(0, |_| holding(rows).len());
    let running = rows.iter().filter(|r| running_of(r) == Some(true)).count();
    (running + held) as i64
}

/// `"s"` unless `n` is one (gen3 `"s"[:n != 1]`).
fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// gen3 `_counts`: `<lanes> lanes, <N> running` and, on a full read, the shell section beside it. `at least N running`
/// when a shell's owner is UNKNOWN; `N running UNKNOWN` for rows the census could not read; `shells UNKNOWN (<why>)` when
/// the process table did not read; `K background shells, not lanes (W working)` for the session's own — the hotfix's
/// line (gen3 9ab1674f8640). A shell is never counted in a lane's number.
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

/// The shell LISTING (`fleet q lanes --json`'s `session_shells`): the session's own, unproven and pending shells, kept
/// whole so an operator sees them even though none is counted. `age_s` is `now - started` as gen3's `int(now - started)`
/// (whole seconds; `null` when the start did not read), `work` is carried only on the session's own shells. An unread
/// source is gen3's `{own: [], why: <why>}` alone, never an empty reading with empty lists mistaken for zero shells.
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

/// One shell: `{id, pids, started, age_s}`, plus `work` on the session's own only (gen3 `Shell.json`; an `unknown` or
/// `pending` shell has no `work` key).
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

/// The readers check's answer (gen3 `readers`): this read's lane total, the fold (the spawn door's `subagents.live`), and
/// the free-slots memo the board and the plan read. `agent_total` is the WHOLE running total, never minus `own_work` —
/// the hotfix's other half (gen3 9ab1674f8640: a shell never sits on the agent side, because it was never counted at
/// all). Any reader that did not read is UNKNOWN and never agreed with.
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

/// The readers check: `fold` is the spawn door's count, `memo` the board's slots memo `(running, at)` where `at` is the
/// memo's epoch stamp. `total` is [`running_total`], already the agents-only number; when a shell's owner or the process
/// table is UNKNOWN the caller passes None (the head says `at least N` or `shells UNKNOWN`, so no exact number holds the
/// others). `agent_total = total` — the shells are not on the agent side to subtract (gen3 9ab1674f8640). This is the
/// one-shot comparison; the caller owns gen3's single re-read of a fold that moved, and passes the re-read value here.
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
        // Four fates (gen3 `_shells_for`): a proved transcript path is a LANE; an empty path the session's OWN; `None`
        // is UNPROVEN only when the search could not read, and PENDING when it read whole and found no start (a young
        // shell: never UNKNOWN).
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

    /// A young shell searched whole with no start found is PENDING, never UNKNOWN: its starter (if any) is in a turn and
    /// already counted, so the head keeps an exact number — neither `shells UNKNOWN`/`at least` nor `shell ownership
    /// UNKNOWN` (gen3 test_one_live_fold.py:198-216, `assertNotIn("at least", head)` with a pending shell present).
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

    /// An ended lane holding a live shell is counted live and shown as such: the harness holds that agent until its
    /// shell's completion, so `N running` is the one fold's number (gen3 `running_total`/`holding`, test_lane_ledger_c.py
    /// `test_an_ended_lane_holding_a_shell_...`: `running + 2 running` beside `2 of them ended holding 2 shells`).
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

    /// The shell listing is gen3's `Shell.json`/`SessionShells.json` shape: `age_s` is whole seconds (gen3's
    /// `int(now - started)`), `work` rides the session's own shells only, and an unread source is `{own: [], why}` alone.
    #[test]
    fn the_shell_listing_is_gen3s_shape_own_work_only_on_the_sessions_own() {
        let shells = SessionShells {
            own: vec![shell("bwork001", true)],
            unknown: vec![shell("bunproven1", false)],
            pending: vec![shell("bfore0001", false)],
            own_work: 1,
            ..SessionShells::default()
        };
        let listed = shells_json(&shells, 160.0);
        assert_eq!(listed["own"][0]["age_s"], json!(60), "age_s is whole seconds, as gen3's int(now - started): {listed}");
        assert!(listed["unknown"][0].get("work").is_none(), "an unproven shell carries no work key: {listed}");
        assert!(listed["pending"][0].get("work").is_none(), "a pending shell carries no work key: {listed}");
        // An unread source is gen3's `{own: [], why: <why>}` alone: no empty lists mistaken for a zero reading.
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
