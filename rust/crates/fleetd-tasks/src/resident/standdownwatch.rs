//!   LAPSE  a hold with an end somebody wrote has run out (its `until`, or `idleassigned::STANDDOWN_LIFT_S` past it
//!   while its re-test was owed): the row counts as work again. Its holder is told once; a row nobody holds is
//!   told to its project's lead (`Tasks::project_lead`).
//!   ASK    a hold with no end and a `reason_test` has reached the end nobody wrote for it, [`DEFAULT_UNTIL_S`]
//!   after the later of its own date and the day this pass began to read ([`SINCE`]). It is an ask, never an end: the
//!   row stays held until the holder or the lead renews it (`fab task standdown ID REASON --until WHEN`) or ends it
//!   (`fab task standdown ID --end WHY`). A hold with no end and no re-test is an owner's park and is never asked of.
//!
//! The reader that decides a row held is the one every nudge reads (`actuator::standdown_hold`), and it is unchanged: a
//! hold with no end stays live, whatever this pass has said.
//!
//! ONCE: the page's key is the row and the end it reached (`bones/standdown-lapse/<row>@<end>`,
//! `bones/standdown-ask/<row>@<end>`) and its words carry no clock, so a restart's repeat is the same keyed row the chat
//! refuses to write twice; this process also remembers what it sent. A hold written anew is a new end and is heard once more.

use super::{mount_row_watch, row_ended, stamp_minute, tell_once, Rows, Tell};
use crate::actuator;
use fleetd_bones::clock::Outcome;
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:standdown-watch";
/// How long a hold with no end holds before its renewal is asked: a week.
const DEFAULT_UNTIL_S: f64 = 168.0 * 3600.0;
/// Seconds between two looks: an end is a matter of hours, so five minutes late is on time.
const LOOK_S: f64 = 300.0;
/// A hold with no end that is older counts its default from here, not from its own date, so the holds that predate
/// the pass are asked in a week and not at once.
pub const SINCE: f64 = 1_797_984_000.0;

/// The project's lead seat, or why none (`Tasks::project_lead`).
pub type LeadOf = super::rowclock::LeadOf;

pub struct Binds {
    pub rows: Rows,
    pub lead: LeadOf,
    pub tell: Tell,
}

/// One open row whose hold asks to be heard of.
#[derive(Clone, Debug, PartialEq)]
pub enum Due {
    /// A hold with a written end ran out at `at`: the row counts as work again.
    Lapsed { id: String, holder: String, project: String, title: String, reason: String, at: f64 },
    /// A hold with no end reached its default end at `at`: it stays held until renewed or ended. `set` is the hold's own
    /// date, 0 when it carries none that reads.
    Ask { id: String, holder: String, project: String, title: String, reason: String, reason_test: String, set: f64, at: f64 },
    /// The time the row's `--recheck` set came at `at`; `what` is its next step and first criterion.
    Recheck { id: String, holder: String, what: String, at: f64 },
}

impl Due {
    pub fn id(&self) -> &str {
        match self {
            Due::Lapsed { id, .. } | Due::Ask { id, .. } | Due::Recheck { id, .. } => id,
        }
    }

    /// The page's key: the row and the end it reached, so a hold written anew is a new word.
    fn key(&self) -> String {
        match self {
            Due::Lapsed { id, at, .. } => format!("bones/standdown-lapse/{id}@{}", *at as i64),
            Due::Ask { id, at, .. } => format!("bones/standdown-ask/{id}@{}", *at as i64),
            Due::Recheck { id, at, .. } => format!("bones/recheck/{id}@{}", *at as i64),
        }
    }
}

/// Who holds the row: its owner, else the seat that claimed it, else nobody.
fn holder(row: &Map<String, Value>) -> String {
    if let Some(owner) = row.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unowned")) {
        return owner.to_owned();
    }
    row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .find_map(|r| r.split_once(':').filter(|(kind, who)| kind.eq_ignore_ascii_case("claimed") && !who.trim().is_empty()).map(|(_, who)| who.to_owned()))
        .unwrap_or_default()
}

fn cut(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

/// The word a row owes its owner because the time it set to look again has come.
fn recheck(id: &str, row: &Map<String, Value>, now: f64) -> Option<Due> {
    let at = crate::verbs::recheck_at(row).filter(|at| *at <= now)?;
    let holder = holder(row);
    if holder.is_empty() || actuator::standdown_hold_map(row, now, super::idleassigned::STANDDOWN_LIFT_S).is_some() { return None; }
    let criterion = row.get("criteria").and_then(|c| c[0].as_str());
    let what = [row.get("next").and_then(Value::as_str), criterion].into_iter().flatten()
        .map(|t| cut(t, 160)).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(", ");
    Some(Due::Recheck { id: id.to_owned(), holder, what, at })
}

/// Each open row that is owed a word at `now`, by id: its hold reached its end, or its recheck time came.
pub fn due(rows: &BTreeMap<String, Arc<Map<String, Value>>>, now: f64) -> Vec<Due> {
    let mut out = Vec::new();
    for (id, row) in rows {
        if row_ended(row) { continue; }
        out.extend(recheck(id, row, now));
        let Some(hold) = row.get("standdown").filter(|v| !v.is_null()).and_then(Value::as_object) else { continue; };
        let reason = cut(hold.get("reason").and_then(Value::as_str).unwrap_or(""), 160);
        if reason.is_empty() { continue; }
        let text = |f: &str| row.get(f).and_then(Value::as_str).map(str::trim).unwrap_or("");
        let (held_by, project, title) = (holder(row), text("project").to_owned(), cut(text("title"), 120));
        if let Some(end) = actuator::standdown_end(hold, super::idleassigned::STANDDOWN_LIFT_S) {
            if now >= end && end >= SINCE {
                out.push(Due::Lapsed { id: id.clone(), holder: held_by, project, title, reason, at: end });
            }
        } else if let Some(end) = actuator::standdown_default_end(hold, DEFAULT_UNTIL_S, SINCE) {
            if now >= end {
                let reason_test = cut(hold.get("reason_test").and_then(Value::as_str).unwrap_or(""), 300);
                out.push(Due::Ask { id: id.clone(), holder: held_by, project, title, reason, reason_test, set: hold_ts(hold), at: end });
            }
        }
    }
    out
}

/// A hold's own date, as a number or as the text of one; 0 when it carries neither.
fn hold_ts(hold: &Map<String, Value>) -> f64 {
    hold.get("ts").and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|t| t.trim().parse::<f64>().ok()))).unwrap_or(0.0)
}

/// One pass: tell the holder of each due row not yet told, or its project's lead when nobody holds it. `told` holds the
/// keys already sent by this process and is pruned to the rows still due. Returns the keys sent now; a page that did not
/// leave is tried again next pass.
pub fn pass(due: &[Due], told: &mut BTreeSet<String>, lead_of: &LeadOf, tell: &Tell) -> Result<Vec<String>, String> {
    told.retain(|key| due.iter().any(|d| &d.key() == key));
    let (mut sent, mut failed) = (Vec::new(), Vec::new());
    for d in due {
        let key = d.key();
        if told.contains(&key) { continue; }
        let (holder, project) = match d {
            Due::Lapsed { holder, project, .. } | Due::Ask { holder, project, .. } => (holder, project.as_str()),
            Due::Recheck { holder, .. } => (holder, ""),
        };
        let to = if !holder.is_empty() {
            holder.clone()
        } else {
            match lead_of(project) {
                Ok(s) if !s.trim().is_empty() => s,
                Ok(_) => { failed.push(format!("{}: nobody holds it and {} names no lead", d.id(), project)); continue; }
                Err(why) => { failed.push(format!("{}: the lead did not read ({why})", d.id())); continue; }
            }
        };
        let text = match d {
            Due::Recheck { id, what, .. } => format!("[ACT] @{to} {id}: the time you set to look again has come: {what}"),
            Due::Lapsed { id, title, reason, at, .. } => format!(
                "[FYI] @{to} the stand-down on {id} ({title}) ended at {}: \"{reason}\". The row counts as work again and is named to its holder from now. fab task show {id}",
                stamp_minute(*at)),
            Due::Ask { id, title, reason, reason_test, set, .. } => format!(
                "[ASK] @{to} {id} ({title}) has been stood down{}: \"{reason}\". Its re-test is: {reason_test}. \
                 Renew it (fab task standdown {id} REASON --until WHEN) or end it (fab task standdown {id} --end WHY). \
                 Until one of you does, it stays held and no seat is asked for it.",
                if *set > 0.0 { format!(" with no end since {}", stamp_minute(*set)) } else { String::new() }),
        };
        match tell_once(tell, told, &to, &text, key, d.id()) {
            Ok(Some(key)) => sent.push(key),
            Ok(None) => {}
            Err(why) => failed.push(why),
        }
    }
    if failed.is_empty() { Ok(sent) } else { Err(failed.join("; ")) }
}

/// Mount the tick.
pub fn mount(bones: &Bones, binds: Binds) -> Result<(), String> {
    let Binds { rows, lead, tell } = binds;
    mount_row_watch(
        bones,
        TICK,
        "each open task row whose stand-down reached its end or whose recheck time came is heard of once: a written end that ran out is told to its holder, a hold with no end and a re-test is asked to be renewed or ended after a week, a recheck time is told to its owner",
        LOOK_S,
        move |_root, now, told| {
            let rows = match rows() {
                Ok(r) => r,
                Err(why) => return (LOOK_S, Outcome::Failed(format!("the task rows did not read ({why})"))),
            };
            let found = due(&rows, now);
            let outcome = match pass(&found, told, &lead, &tell) {
                Ok(sent) if sent.is_empty() => Outcome::Unchanged,
                Ok(_) => Outcome::Changed,
                Err(why) => Outcome::Failed(why),
            };
            (LOOK_S, outcome)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::watch_test_support::{lead, sink};
    use super::*;
    use serde_json::json;

    const DAY: f64 = 86_400.0;

    fn held(id: &str, extra: Value) -> (String, Arc<Map<String, Value>>) {
        let mut row = json!({"id": id, "state": "active", "status": "open", "project": "proj-a", "title": format!("the {id} row"), "owner": "holder-a"});
        if let (Some(row), Some(extra)) = (row.as_object_mut(), extra.as_object()) { row.extend(extra.clone()); }
        (id.to_owned(), Arc::new(row.as_object().unwrap().clone()))
    }

    fn park(ts: Value) -> Value {
        json!({"standdown": {"by": "lead", "reason": "paused by the owner", "reason_test": "fab task show task/68 status is closed", "ts": ts}})
    }

    // danger: stuck: a hold with no end hides a task row forever unless asked once while keeping the hold intact.
    #[test]
    fn a_hold_with_no_end_and_a_retest_is_asked_about_once_at_its_default_end_and_stays_held() {
        let rows = BTreeMap::from([held("task/1", park(json!(SINCE - 90.0 * DAY)))]);
        let end = SINCE + DEFAULT_UNTIL_S;
        assert!(due(&rows, end - 1.0).is_empty());
        let now = end;
        assert_eq!(due(&rows, now), [Due::Ask {
            id: "task/1".into(), holder: "holder-a".into(), project: "proj-a".into(), title: "the task/1 row".into(),
            reason: "paused by the owner".into(), reason_test: "fab task show task/68 status is closed".into(), set: SINCE - 90.0 * DAY, at: end,
        }]);
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        assert_eq!(pass(&due(&rows, now), &mut told, &lead(), &tell).unwrap().len(), 1);
        assert!(pass(&due(&rows, now), &mut told, &lead(), &tell).unwrap().is_empty(), "a second pass asks none");
        {
            let sent = said.lock().unwrap();
            assert_eq!(sent.len(), 1, "exactly one page: {sent:?}");
            assert_eq!(sent[0].0, "holder-a");
            assert!(sent[0].2.starts_with("bones/standdown-ask/task/1@"), "{sent:?}");
            assert!(sent[0].1.contains("fab task standdown task/1 --end WHY") && sent[0].1.contains("fab task show task/68 status is closed"), "{sent:?}");
        }
        let row = Value::Object((*rows["task/1"]).clone());
        let held_why = actuator::standdown_hold(&row, now + 365.0 * DAY, crate::resident::idleassigned::STANDDOWN_LIFT_S).map(|(why, _)| why);
        assert_eq!(held_why.as_deref(), Some("stood down: paused by the owner"), "a default end is an ask, never an end");
    }

    // danger: stuck: a hold dated after the pass shipped must count from its own date, and an owner's park with no re-test must never be asked.
    #[test]
    fn a_hold_written_since_the_pass_counts_its_default_from_its_own_date_and_a_park_stays_silent() {
        let late = SINCE + DAY;
        let rows = BTreeMap::from([
            held("task/1", park(json!(late))),
            held("task/2", park(json!(late.to_string()))),
            held("task/3", json!({"standdown": {"by": "lead", "reason": "held by the owner's ruling", "ts": 1.0}})),
        ]);
        let end = late + DEFAULT_UNTIL_S;
        assert!(due(&rows, end - 1.0).is_empty(), "not before its own week is up");
        let found = due(&rows, end);
        let ids: Vec<&str> = found.iter().map(Due::id).collect();
        assert_eq!(ids, ["task/1", "task/2"], "number and text dates match; owner park without re-test stays silent");
        let written = json!({"by": "lead", "reason": "held", "reason_test": "a test", "until": SINCE + DAY});
        assert_eq!(actuator::standdown_default_end(written.as_object().unwrap(), DEFAULT_UNTIL_S, SINCE), None);
    }

    // danger: reached-people: a row's own recheck time passed and nobody was told, so it waited on a timer in a dead session.
    #[test]
    fn a_passed_recheck_time_is_told_to_its_owner_once_per_time_set() {
        let now = SINCE + 10.0 * DAY;
        let row = |touched: f64, extra: Value| {
            let mut v = json!({"touched": touched, "recheck_s": 3600.0, "next": "read the job", "criteria": ["seen live"]});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            v
        };
        let rows = BTreeMap::from([
            held("task/1", row(now - 3601.0, json!({}))),
            held("task/2", row(now - 10.0, json!({}))),
            held("task/3", row(now - 3601.0, json!({"state": "closed"}))),
            held("task/4", row(now - 3601.0, json!({"owner": null}))),
            held("task/5", row(now - 3601.0, json!({"standdown": {"by": "lead", "reason": "parked", "ts": now}}))),
        ]);
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        pass(&due(&rows, now), &mut told, &lead(), &tell).unwrap();
        pass(&due(&rows, now + 60.0), &mut told, &lead(), &tell).unwrap();
        let sent = said.lock().unwrap();
        assert_eq!(sent.len(), 1, "one row, once: {sent:?}");
        assert_eq!((sent[0].0.as_str(), sent[0].1.as_str()), ("holder-a", "[ACT] @holder-a task/1: the time you set to look again has come: read the job, seen live"));
        let again = BTreeMap::from([held("task/1", row(now, json!({})))]);
        assert_eq!(due(&again, now + 3600.0).len(), 1, "a new time set is heard again");
    }

    // danger: stuck: a lapsed stand-down must tell its holder or project lead once so the resumed work is picked up.
    #[test]
    fn a_hold_whose_written_end_ran_out_is_told_once_to_its_holder_or_the_leads() {
        let now = SINCE + 10.0 * DAY;
        let hold = |until: Value| json!({"standdown": {"by": "lead", "reason": "hold for the review", "until": until}});
        let rows = BTreeMap::from([
            held("task/1", hold(json!(now - 10.0))),
            held("task/2", json!({"owner": null, "standdown": {"by": "lead", "reason": "hold for the review", "until": now - 10.0}})),
            held("task/3", json!({"standdown": {"by": "lead", "reason": "hold for the review", "until": now - 10.0, "reason_test": "fab task show task/68"}})),
            held("task/4", hold(json!(SINCE - 100.0))),
            held("task/5", json!({"state": "closed", "standdown": {"by": "lead", "reason": "hold for the review", "until": now - 10.0}})),
            held("task/6", hold(json!(now + 100.0))),
        ]);
        let found = due(&rows, now);
        let ids: Vec<&str> = found.iter().map(Due::id).collect();
        assert_eq!(ids, ["task/1", "task/2"], "a re-test still owed, an end before the pass, a closed row and an end ahead are not due");
        let (tell, said) = sink();
        let mut told = BTreeSet::new();
        assert_eq!(pass(&due(&rows, now), &mut told, &lead(), &tell).unwrap().len(), 2);
        assert!(pass(&due(&rows, now + 60.0), &mut told, &lead(), &tell).unwrap().is_empty(), "a second pass tells none");
        let sent = said.lock().unwrap();
        assert_eq!((sent[0].0.as_str(), sent[1].0.as_str()), ("holder-a", "proj-a-lead"), "the holder, and the lead where nobody holds it: {sent:?}");
        assert!(sent[0].2.starts_with("bones/standdown-lapse/task/1@") && sent[0].1.contains("counts as work again"), "{sent:?}");
        let found = due(&rows, now + crate::resident::idleassigned::STANDDOWN_LIFT_S);
        let ids: Vec<&str> = found.iter().map(Due::id).collect();
        assert_eq!(ids, ["task/1", "task/2", "task/3", "task/6"], "and the one whose end was still ahead has passed it");
    }
}
