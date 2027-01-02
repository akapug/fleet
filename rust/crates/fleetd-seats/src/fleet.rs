//! `fleet fleet [--json] | drain | wake` — live agent composition census and whole-fleet manual drain/wake.
//!
//! Duty 1 owns the verb; [`serve_call`] is what [`crate::duty::SeatsDuty::fleet_call`] calls.

use crate::census::Row;
use crate::duty::{as_help, json_answer, not_served_flag, require_manage, DutyHostSettings};
use crate::fleetdrain as fd;
use crate::wake::rest::RestRecord;
use crate::wake::Reader;
use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;


const FLEET_LEVERS: [(&str, &str); 6] = [
    ("furlough", "A furlough was a rest with no end: `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("recall", "A recall ended a furlough's rests: `fleet seat rest <seat> --end`, then `fleet seat resume <seat>`."),
    ("phase", "The maintenance phase gate is not carried. `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("park", "The maintenance phase gate is not carried. `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("reboot-plan", "`fleet reboot` reads and acts on the reboot plan."),
    ("hold", "The pane host's upgrade hold is not carried. `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
];

const USAGE: &str = "usage: fleet fleet [--json] | drain [flags] | wake [flags]";
const STOP_USAGE: &str = "usage: fleet stop SEAT | --project P | --all [--because TEXT] [--dry-run]\nEvery named agent is held first (nothing wakes it, also after a restart), then what runs of it is ended now: its turn, its helpers, the commands it started. `fleet start` with the same words brings back exactly those.";
const START_USAGE: &str = "usage: fleet start SEAT | --project P | --all [--dry-run]";
/// How long the cut waits for an agent's processes to end before it signals them.
const CUT_EXIT_S: f64 = 6.0;
/// And how long a command left behind has after each signal.
const LEFT_EXIT_S: f64 = 1.0;
/// Programs that serve more than the agent whose shell happened to start them, and so are never ended as its own.
const SHARED: &[&str] = &["tmux", "fleetd", "fabd", "sccache", "gpg-agent"];
/// How long after its answer an agent that stopped itself is cut.
const SELF_CUT_AFTER_S: f64 = 4.0;
const DRAIN_USAGE: &str = "usage: fleet fleet drain [--because TEXT] [--until T] [--soft-until T] [--seat S]... [--family F]... [--dry-run] [--json] [--status]\n--soft-until T: from now no seat of the scope starts a new helper and running ones go on; the drain comes when none runs, at T at the latest. `fleet fleet wake` calls it off.";
const WAKE_USAGE: &str = "usage: fleet fleet wake [--epoch E] [--seat S]... [--family F]... [--others-stay-down TEXT] [--idle S]... [--dry-run] [--json] [--status]";

/// Whether `fleet fleet <rest...>` writes state (drain or wake without `--dry-run`, `--status`, or help).
pub fn writes<S: AsRef<str>>(rest: &[S]) -> bool {
    match rest.first().map(AsRef::as_ref) {
        Some("drain" | "wake" | "stop" | "start") => !rest[1..].iter().any(|w| matches!(w.as_ref(), "--dry-run" | "--status" | "--help" | "-h")),
        _ => false,
    }
}

/// The `by_seat` a seat owns, living as the census filed it (mains by their own seat; a child by its parent's).
fn seat_rows<'a>(census: &'a crate::census::Census, seat: &str) -> Vec<&'a Row> {
    let pids = census.by_seat.get(seat);
    census.rows.iter().filter(|row| pids.is_some_and(|list| list.contains(&row.pid))).collect()
}

fn tilde(path: Option<&str>) -> Option<String> {
    let path = path.filter(|p| !p.is_empty())?;
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    Some(if path == home || path.starts_with(&format!("{home}/")) {
        format!("~{}", &path[home.len()..])
    } else {
        path.to_owned()
    })
}

fn seat_src(seat: &Option<String>) -> Value {
    seat.as_deref().map(|_| json!("env")).unwrap_or(Value::Null)
}

pub(crate) fn serve_call(duty: &crate::duty::SeatsDuty, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
    if let Some(first) = rest.first() {
        match first.as_str() {
            "drain" => return serve_drain(duty, call, &rest[1..]),
            "wake" => return serve_wake(duty, call, &rest[1..]),
            "stop" => return serve_stop(duty, call, &rest[1..]),
            "start" => return serve_start(duty, call, &rest[1..]),
            "reboot-plan" => return reboot_plan(duty),
            _ => {}
        }
        if let Some((_, why)) = FLEET_LEVERS.iter().find(|(lever, _)| *lever == first) {
            return CliAnswer::refuse(1, format!("fleet fleet {first}: not in fleet 0.1 yet. {why}"));
        }
        if !first.starts_with('-') {
            let mut all = vec!["drain", "wake"];
            all.extend(FLEET_LEVERS.iter().map(|(l, _)| *l));
            return CliAnswer::refuse(2, format!("usage: fleet fleet [--json] | {}", all.join(" | ")));
        }
    }
    let mut json_mode = false;
    let mut positional = false;
    for word in rest {
        match word.as_str() {
            "--json" => json_mode = true,
            "--help" | "-h" => return as_help(rest, CliAnswer::refuse(2, USAGE.to_owned())),
            flag if flag.starts_with("--") => return not_served_flag(flag),
            _ => positional = true,
        }
    }
    if positional {
        return CliAnswer::refuse(2, USAGE.to_owned());
    }
    let census = duty.walk_census_cached();
    let (panes, pane_error) = match duty.read_panes() {
        Ok(panes) => (Some(panes), None),
        Err(err) => (None, Some(err)),
    };
    let panes = panes.unwrap_or_default();
    let register = duty.register();
    let mut rows: Vec<Value> = Vec::new();
    for row in census.rows.iter().filter(|row| !row.child) {
        let seat = row.seat.as_deref();
        let record = seat.and_then(|s| duty.cached_seat_record(&register, s).ok().flatten());
        let handle = record.as_ref().and_then(|r| r.get("handle")).and_then(Value::as_str).filter(|h| !h.is_empty());
        let live = handle.map(|h| panes.iter().any(|p| p.handle == h));
        let kids = seat.map(|s| seat_rows(&census, s).into_iter().filter(|r| r.child).count()).unwrap_or(0);
        let mut doc = Map::new();
        doc.insert("pid".into(), json!(row.pid));
        doc.insert("seat".into(), seat.map(|s| json!(s)).unwrap_or(Value::Null));
        doc.insert("seat_src".into(), seat_src(&row.seat));
        doc.insert("sid".into(), row.session.as_deref().map(|s| json!(s)).unwrap_or(Value::Null));
        doc.insert("candidates".into(), if row.session.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
            json!(Vec::<String>::new())
        } else {
            let cand = match (&row.kind, &row.home, &row.cwd) {
                (crate::census::Kind::Anthropic, Some(home), Some(cwd)) => crate::census::claude_sessions(home, cwd),
                _ => Vec::new(),
            };
            json!(cand)
        });
        doc.insert("double_open".into(), json!(row.session_shared));
        doc.insert("home".into(), tilde(row.home.as_deref()).map(|h| json!(h)).unwrap_or(Value::Null));
        doc.insert("cwd".into(), row.cwd.as_deref().map(|c| json!(c)).unwrap_or(Value::Null));
        doc.insert("pane".into(), live.unwrap_or(false).then(|| handle.unwrap_or("")).filter(|h| !h.is_empty()).map(|h| json!(h)).unwrap_or(Value::Null));
        doc.insert("harness".into(), record.as_ref().and_then(|r| r.get("harness")).cloned().unwrap_or(Value::Null));
        doc.insert("subagents".into(), json!(kids));
        rows.push(Value::Object(doc));
    }
    let doc = json!({
        "census_failed": listing_failed(&census),
        "census_partial": !census.complete(),
        "pane_error": pane_error.as_deref(),
        "rows": rows,
    });
    if json_mode {
        return json_answer(&doc);
    }
    let mut lines = vec![format!("fleet fleet - {} live agent process(es)", rows.len())];
    for row in &rows {
        lines.push(format!(
            "  {:<8} {:<24} {:<13} {:<10} {}",
            row["pid"],
            row["seat"].as_str().unwrap_or("(no seat)"),
            row["harness"].as_str().unwrap_or("-"),
            row["sid"].as_str().map(|s| &s[..8.min(s.len())]).unwrap_or("-"),
            row["cwd"].as_str().unwrap_or("-"),
        ));
    }
    let notes = pane_error.as_deref().map(|e| vec![format!("fleet fleet: {e}")]).unwrap_or_default();
    CliAnswer { lines, notes, rc: 0 }
}

fn listing_failed(census: &crate::census::Census) -> bool {
    matches!(census.sources.get(&crate::census::Source::ProcListing), Some(crate::census::SourceState::Unreadable(_)))
}

/// Non-negative floor for sleep durations passed to `safe_duration_secs`.
const SLEEP_FLOOR_S: f64 = 0.0;

fn serve_status(duty: &crate::duty::SeatsDuty, verb: &str, json_mode: bool) -> CliAnswer {
    match fd::read_latest(duty.global()) {
        Reader::Read(mut m) => {
            let census = duty.walk_census_cached();
            let holders = crate::wake::relaunch::SessionHolders::walk(duty.proc_root());
            let (records, unread) = duty.records_with_errors().unwrap_or_default();
            count_helpers_with(duty, &census, &holders, &records, &unread, &mut m.members, false);
            if json_mode {
                json_answer(&json!(m))
            } else {
                CliAnswer::out(0, m.status_lines())
            }
        }
        Reader::Absent => {
            if json_mode {
                json_answer(&json!({"status": "absent", "why": "no fleet drain manifest recorded"}))
            } else {
                CliAnswer::out(0, vec!["fleet drain: no drain recorded".to_owned()])
            }
        }
        Reader::Unknown(why) => CliAnswer::refuse(1, format!("fleet fleet {verb}: the fleet drain manifest is UNKNOWN ({why})")),
    }
}

fn build_scope(seats: Vec<String>, families: Vec<String>, label: &str) -> Result<Option<fd::Scope>, String> {
    if !seats.is_empty() && !families.is_empty() {
        return Err(format!("{label}: --seat and --family cannot be combined"));
    }
    if !seats.is_empty() {
        Ok(Some(fd::Scope::Seat(seats)))
    } else if !families.is_empty() {
        Ok(Some(fd::Scope::Family(families)))
    } else {
        Ok(None)
    }
}

fn serve_drain(duty: &crate::duty::SeatsDuty, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
    let mut because: Option<String> = None;
    let mut until_word: Option<String> = None;
    let mut soft_word: Option<String> = None;
    let mut seats: Vec<String> = Vec::new();
    let mut families: Vec<String> = Vec::new();
    let mut dry = false;
    let mut json_mode = false;
    let mut status = false;
    let mut i = 0;
    while i < rest.len() {
        let take = |idx: usize| -> Result<String, CliAnswer> {
            rest.get(idx + 1)
                .filter(|v| !v.starts_with("--"))
                .cloned()
                .ok_or_else(|| CliAnswer::refuse(2, format!("fleet fleet drain: {} wants one value\n{DRAIN_USAGE}", rest[idx])))
        };
        match rest[i].as_str() {
            "--because" => { because = Some(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--until" => { until_word = Some(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--soft-until" => { soft_word = Some(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--seat" => { seats.push(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--family" => { families.push(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--dry-run" => { dry = true; i += 1; }
            "--json" => { json_mode = true; i += 1; }
            "--status" => { status = true; i += 1; }
            "--help" | "-h" => return as_help(rest, CliAnswer::refuse(2, DRAIN_USAGE.to_owned())),
            other => return CliAnswer::refuse(2, format!("fleet fleet drain: {other} is not a word it takes\n{DRAIN_USAGE}")),
        }
    }
    if status {
        return serve_status(duty, "drain", json_mode);
    }
    let scope = match build_scope(seats, families, "fleet fleet drain") {
        Ok(s) => s,
        Err(why) => return CliAnswer::refuse(2, format!("{why}\n{DRAIN_USAGE}")),
    };
    let because = match because {
        Some(b) if b.trim().is_empty() => return CliAnswer::refuse(2, format!("fleet fleet drain: --because must not be empty\n{DRAIN_USAGE}")),
        Some(b) => b.trim().to_owned(),
        None => "whole-fleet drain".to_owned(),
    };
    let now = crate::record::now_epoch();
    let zone = crate::lifecycle::owner_zone(duty.global());
    let time = |word: Option<String>, flag: &str| match word {
        Some(word) => match crate::lifecycle::parse_until(&word, now, &zone) {
            (Some(ts), None) => Ok(Some(ts)),
            (_, why) => Err(CliAnswer::refuse(2, format!("fleet fleet drain: {}", why.unwrap_or_else(|| format!("invalid {flag}"))))),
        },
        None => Ok(None),
    };
    let (until, soft_until) = match (time(until_word, "--until"), time(soft_word, "--soft-until")) {
        (Ok(until), Ok(soft_until)) => (until, soft_until),
        (Err(refused), _) | (_, Err(refused)) => return refused,
    };
    if soft_until.zip(until).is_some_and(|(soft, rest)| rest <= soft) {
        return CliAnswer::refuse(2, "fleet fleet drain: --until ends the rests before --soft-until begins them".to_owned());
    }
    let label = "fleet fleet drain";
    if !dry {
        let Some(call) = call else {
            return CliAnswer::refuse(2, format!("{label}: refused - caller identity is required for a live drain"));
        };
        if let Err(denied) = require_manage(duty, call, label, None) {
            return denied;
        }
    }
    let hs = DutyHostSettings { global: duty.global(), state_root: duty.state_root() };
    let cfg = match fd::DrainConfig::read(&hs) {
        Ok(c) => c,
        Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")),
    };
    let by = call.and_then(|c| c.caller_text("name")).unwrap_or("owner").to_owned();
    let ports = DutyDrainPorts { duty, by: by.clone(), one: OneRead::over(duty, scope.as_ref()), dry };
    let req = fd::DrainRequest { by, because, until, scope, dry };
    // The soft phase is carried on by the seat waker: without it the phase would wait for ever.
    let waker_off = || crate::duty::read_settings_map(duty.global()).unwrap_or_default().get("seats.seat_wake") == Some(&Value::Bool(false));
    let run = match soft_until {
        Some(_) if waker_off() => return CliAnswer::refuse(1, format!("{label}: --soft-until needs the seat waker, and seats.seat_wake is off here")),
        Some(at) => fd::soft(&ports, duty.global(), &req, &cfg, at),
        None => fd::drain(&ports, duty.global(), &req, &cfg),
    };
    match run {
        Ok(mut manifest) => {
            if dry || soft_until.is_some() {
                let holders = ports.one.holders(duty.proc_root());
                let (records, unread) = match &ports.one.loaded {
                    Ok((records, unread)) => (records, unread),
                    Err(_) => (&ports.one.empty_records, &ports.one.empty_unread),
                };
                count_helpers_with(
                    duty,
                    &ports.one.census,
                    holders,
                    records,
                    unread,
                    &mut manifest.members,
                    dry && soft_until.is_none(),
                );
            }
            let rc = if manifest.held.is_empty() { 0 } else { 1 };
            if json_mode {
                let mut ans = json_answer(&json!(manifest));
                ans.rc = rc;
                ans
            } else {
                let mut lines = vec![match soft_until {
                    Some(at) => format!(
                        "{label}: {}epoch {} - {} seat(s) start no new helper{}, running ones go on; the drain comes when none runs, at {} at the latest. `fleet fleet wake` calls it off",
                        if manifest.dry { "DRY SOFT " } else { "SOFT " },
                        manifest.epoch,
                        manifest.members.len(),
                        if manifest.dry { " (would)" } else { " from now" },
                        crate::helperdoor::clock(at),
                    ),
                    None => manifest.drain_summary(),
                }];
                lines.extend(manifest.helper_lines());
                CliAnswer::out(rc, lines)
            }
        }
        Err(why) => CliAnswer::refuse(1, format!("{label}: {why}")),
    }
}

fn serve_wake(duty: &crate::duty::SeatsDuty, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
    let mut epoch: Option<String> = None;
    let mut seats: Vec<String> = Vec::new();
    let mut families: Vec<String> = Vec::new();
    let mut others_down: Option<String> = None;
    let mut idle: Vec<String> = Vec::new();
    let mut dry = false;
    let mut json_mode = false;
    let mut status = false;
    let mut i = 0;
    while i < rest.len() {
        let take = |idx: usize| -> Result<String, CliAnswer> {
            rest.get(idx + 1)
                .filter(|v| !v.starts_with("--"))
                .cloned()
                .ok_or_else(|| CliAnswer::refuse(2, format!("fleet fleet wake: {} wants one value\n{WAKE_USAGE}", rest[idx])))
        };
        match rest[i].as_str() {
            "--epoch" => { epoch = Some(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--seat" => { seats.push(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--family" => { families.push(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--others-stay-down" => { others_down = Some(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--idle" => { idle.push(match take(i) { Ok(v) => v, Err(e) => return e }); i += 2; }
            "--dry-run" => { dry = true; i += 1; }
            "--json" => { json_mode = true; i += 1; }
            "--status" => { status = true; i += 1; }
            "--help" | "-h" => return as_help(rest, CliAnswer::refuse(2, WAKE_USAGE.to_owned())),
            other => return CliAnswer::refuse(2, format!("fleet fleet wake: {other} is not a word it takes\n{WAKE_USAGE}")),
        }
    }
    if status {
        return serve_status(duty, "wake", json_mode);
    }
    let scope = match build_scope(seats, families, "fleet fleet wake") {
        Ok(s) => s,
        Err(why) => return CliAnswer::refuse(2, format!("{why}\n{WAKE_USAGE}")),
    };
    let label = "fleet fleet wake";
    if !dry {
        let Some(call) = call else {
            return CliAnswer::refuse(2, format!("{label}: refused - caller identity is required for a live wake"));
        };
        if let Err(denied) = require_manage(duty, call, label, None) {
            return denied;
        }
    }
    let hs = DutyHostSettings { global: duty.global(), state_root: duty.state_root() };
    let cfg = match fd::WakeConfig::read(&hs) {
        Ok(c) => c,
        Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")),
    };
    let by = call.and_then(|c| c.caller_text("name")).unwrap_or("owner").to_owned();
    let scoped = scope.is_some() || !idle.is_empty() || others_down.is_some();
    match fd::call_off(duty.global(), epoch.as_deref(), scoped, &by, crate::record::now_epoch(), dry) {
        Ok(None) => {}
        Ok(Some(said)) if json_mode => return json_answer(&json!({"soft": said})),
        Ok(Some(said)) => return CliAnswer::out(0, vec![format!("{label}: {said}")]),
        Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")),
    }
    let ports = DutyWakePorts { duty, by: by.clone(), started_is_running: false };
    let req = fd::WakeRequest { by, epoch, scope, others_down, idle, dry };
    match fd::wake(&ports, duty.global(), &req, &cfg) {
        Ok(report) => {
            let rc = if report.held.is_empty() { 0 } else { 1 };
            if json_mode {
                let mut ans = json_answer(&json!(report));
                ans.rc = rc;
                ans
            } else {
                CliAnswer::out(rc, vec![report.summary_line(&cfg)])
            }
        }
        Err(why) => CliAnswer::refuse(1, format!("{label}: {why}")),
    }
}

/// The agents a stop or a start names: one, a project's, or all. `Ok(None)` is all.
fn named(duty: &crate::duty::SeatsDuty, rest: &[String], label: &str, usage: &str, because: &mut Option<String>) -> Result<Option<Vec<String>>, CliAnswer> {
    let (mut seats, mut project, mut all) = (Vec::new(), None, false);
    let mut i = 0;
    while i < rest.len() {
        let value = || rest.get(i + 1).filter(|v| !v.starts_with("--") && !v.trim().is_empty()).cloned()
            .ok_or_else(|| CliAnswer::refuse(2, format!("{label}: {} wants one value\n{usage}", rest[i])));
        match rest[i].as_str() {
            "--project" => { project = Some(value()?); i += 1; }
            "--because" if label == "fleet stop" => { *because = Some(value()?.trim().to_owned()); i += 1; }
            "--all" => all = true,
            "--dry-run" => {}
            "--help" | "-h" => return Err(as_help(rest, CliAnswer::refuse(2, usage.to_owned()))),
            word if !word.starts_with('-') => seats.push(word.to_owned()),
            _ => return Err(CliAnswer::refuse(2, usage.to_owned())),
        }
        i += 1;
    }
    if usize::from(!seats.is_empty()) + usize::from(project.is_some()) + usize::from(all) != 1 {
        return Err(CliAnswer::refuse(2, usage.to_owned()));
    }
    if all {
        return Ok(None);
    }
    let records = duty.records().map_err(|why| CliAnswer::refuse(1, format!("{label}: the register did not read ({why}); nothing was changed")))?;
    if let Some(wanted) = project {
        let (key, of_it) = crate::team::agents_of(duty.global(), &wanted, &records)
            .map_err(|why| CliAnswer::refuse(1, format!("{label}: the projects did not read ({why}); nothing was changed")))?
            .ok_or_else(|| CliAnswer::refuse(1, format!("{label}: no project {wanted} is registered")))?;
        seats = of_it;
        if seats.is_empty() {
            return Err(CliAnswer::refuse(1, format!("{label}: no agent's record names the project {key}")));
        }
    } else if let Some(unknown) = seats.iter().find(|seat| !records.contains_key(*seat)) {
        return Err(CliAnswer::refuse(1, format!("{label}: no seat named {unknown}")));
    }
    Ok(Some(seats))
}

/// Those of `seats` the caller may `act` on, by the one right a single stop or start asks ([`SeatsDuty::may_run`]), and a
/// line for each it may not.
fn permitted(duty: &crate::duty::SeatsDuty, call: &Call<'_>, label: &str, act: &str, seats: Vec<String>) -> (Vec<String>, Vec<(String, String)>) {
    let (mut may, mut may_not) = (Vec::new(), Vec::new());
    for seat in seats {
        match duty.may_run(call, label, act, &seat) {
            Ok(()) => may.push(seat),
            Err(why) => may_not.push((seat, why)),
        }
    }
    (may, may_not)
}

fn serve_stop(duty: &crate::duty::SeatsDuty, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
    let label = "fleet stop";
    let mut because = None;
    let named = match named(duty, rest, label, STOP_USAGE, &mut because) { Ok(n) => n, Err(answer) => return answer };
    let Some(call) = call else { return CliAnswer::refuse(2, format!("{label}: refused - caller identity is required")) };
    let Some(by) = call.caller_text("name").filter(|n| !n.is_empty()).map(str::to_owned) else { return CliAnswer::refuse(2, format!("{label}: refused - caller identity has no name")) };
    let seats = match named {
        Some(seats) => seats,
        None => {
            if let Err(denied) = require_manage(duty, call, "fleet stop --all", None) {
                return denied;
            }
            match duty.records() {
                Ok(records) => records.into_keys().collect(),
                Err(why) => return CliAnswer::refuse(1, format!("{label}: the register did not read ({why}); nothing was stopped")),
            }
        }
    };
    let (seats, denied) = permitted(duty, call, label, "stop", seats);
    if rest.iter().any(|w| w == "--dry-run") {
        let pending = CliAnswer::refuse(1, format!("{label} --dry-run: the preview was not read when this answer was due; nothing was changed"));
        return duty.answer_in_time(call.deadline, "fleet", label, pending, move |duty| preview_stop(duty, by, &seats, &denied));
    }
    if seats.is_empty() {
        return CliAnswer::refuse(2, denied.first().map_or_else(|| format!("{label}: there is nobody to stop"), |(_, why)| why.clone()));
    }
    let because = match because {
        Some(words) => format!("stopped by {by}: {words}"),
        None => format!("stopped by {by}"),
    };
    let own = seats.iter().find(|s| s.eq_ignore_ascii_case(&by)).cloned();
    let pending = CliAnswer::out(0, vec![format!("{label}: {} agent(s) are being stopped and this answer was due before the last one ended; `fleet stop` with the same words says how each stands", seats.len())]);
    let req = fd::StopRequest { by, because, seats, spare: own.clone() };
    duty.answer_in_time(call.deadline, "fleet", label, pending, move |duty| {
        let ports = DutyDrainPorts { duty, by: req.by.clone(), one: OneRead::over(duty, Some(&fd::Scope::Seat(req.seats.clone()))), dry: true };
        let said = fd::stop(&ports, duty.global(), &req);
        duty.invalidate_census_cache();
        if let Some(own) = own {
            let (later, req) = (duty.sibling(), fd::StopRequest { seats: vec![own], spare: None, ..req.clone() });
            std::thread::spawn(move || {
                std::thread::sleep(fleetd_infra::time::safe_duration_secs(SELF_CUT_AFTER_S));
                finish_stop(&later, &req);
            });
        }
        match said {
            Err(why) => CliAnswer::refuse(1, format!("{label}: {why}")),
            Ok(said) => {
                let failed = !denied.is_empty() || said.iter().any(|(_, line)| matches!(line, fd::StopSaid::Failed(_)));
                let mut lines: Vec<String> = said.iter().map(|(seat, line)| format!("{seat}: {}", line.words())).collect();
                lines.extend(denied.iter().map(|(seat, why)| format!("{seat}: could not be stopped: {why}")));
                CliAnswer::out(i32::from(failed), lines)
            }
        }
    })
}

/// What a stop of `seats` would find and do, one line each; reads only.
fn preview_stop(duty: &crate::duty::SeatsDuty, by: String, seats: &[String], denied: &[(String, String)]) -> CliAnswer {
    use fd::DrainPorts as _;
    let label = "fleet stop";
    let records = match duty.records() {
        Ok(records) => records,
        Err(why) => return CliAnswer::refuse(1, format!("{label}: the register did not read ({why}); nothing was changed")),
    };
    let ports = DutyDrainPorts { duty, by, one: OneRead::over(duty, Some(&fd::Scope::Seat(seats.to_vec()))), dry: true };
    let processes = of_agents(duty, &seats.iter().map(String::as_str).collect::<Vec<_>>());
    let book = fd::read_stop(duty.global());
    let now = crate::record::now_epoch();
    let mut lines = Vec::new();
    for seat in seats {
        let Some(record) = records.get(seat) else { continue };
        let state = ports.state(seat);
        if state.as_ref().is_ok_and(|s| s.retired) {
            lines.push(format!("{seat}: left out: it is retired"));
            continue;
        }
        let standing = match fd::standing_rest(&ports, seat, now) {
            Ok(standing) => standing,
            Err(why) => {
                lines.push(format!("{seat}: could not be stopped: {why}"));
                continue;
            }
        };
        let own = crate::relaunchstop::would_end(seat, record, &ports.one.census, duty.proc_root());
        let mut runs = Vec::new();
        if !own.is_empty() {
            runs.push(match &state {
                Ok(s) if s.busy => "a turn is running".to_owned(),
                Ok(s) => format!("its program ({})", s.state),
                Err(why) => format!("its program (state unread: {why})"),
            });
            runs.extend(crate::seatmem::what_ends(duty, record, &own));
        }
        let started: Vec<&str> = processes.iter().filter(|(s, pid, ..)| s == seat && !i32::try_from(*pid).is_ok_and(|p| own.contains(&p))).map(|(.., program)| program.as_str()).collect();
        if !started.is_empty() {
            runs.push(format!("{} process(es) it started ({})", started.len(), started.iter().copied().collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")));
        }
        let runs = if runs.is_empty() { "nothing of it runs".to_owned() } else { runs.join("; ") };
        let stopped_by = standing.as_ref().filter(|rest| matches!(&book, Reader::Read(b) if b.woken_at.is_none() && b.members.iter().any(|m| &m.seat == seat && m.rest_at == Some(rest.at))));
        lines.push(match (stopped_by, &standing) {
            (Some(rest), _) => format!("{seat}: already stopped ({}); {runs}", rest.because),
            (None, Some(rest)) => format!("{seat}: at rest already ({}), and would rest still after a start; {runs}", rest.because),
            (None, None) => format!("{seat}: would be stopped: {runs}"),
        });
    }
    lines.extend(denied.iter().map(|(seat, why)| format!("{seat}: could not be stopped: {why}")));
    if lines.is_empty() {
        lines.push(format!("{label}: there is nobody to stop"));
    }
    lines.push(format!("{label} --dry-run: nothing was changed"));
    CliAnswer::out(0, lines)
}

/// A stop asked again of what it has not cut: its own asker, and one a dead server left between hold and cut.
fn finish_stop(duty: &crate::duty::SeatsDuty, req: &fd::StopRequest) -> String {
    let ports = DutyDrainPorts { duty, by: req.by.clone(), one: OneRead::over(duty, Some(&fd::Scope::Seat(req.seats.clone()))), dry: true };
    let said = fd::stop(&ports, duty.global(), req);
    duty.invalidate_census_cache();
    said.map_or_else(|why| format!("a stop was not finished: {why}"), |said| said.iter().map(|(seat, line)| format!("{seat}: {}", line.words())).collect::<Vec<_>>().join(" | "))
}

/// The seat waker's look: finish a stop whose cut did not end.
pub(crate) fn stop_unfinished_look(duty: &crate::duty::SeatsDuty) -> Option<String> {
    fd::stop_unfinished(duty.global(), crate::record::now_epoch()).map(|req| finish_stop(duty, &req))
}

fn serve_start(duty: &crate::duty::SeatsDuty, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
    let label = "fleet start";
    let named = match named(duty, rest, label, START_USAGE, &mut None) { Ok(n) => n, Err(answer) => return answer };
    let Some(call) = call else { return CliAnswer::refuse(2, format!("{label}: refused - caller identity is required")) };
    let by = call.caller_text("name").unwrap_or("owner").to_owned();
    let book = match fd::read_stop(duty.global()) {
        Reader::Read(book) if book.woken_at.is_none() => book,
        Reader::Read(_) | Reader::Absent => return CliAnswer::out(0, vec![format!("{label}: nobody is stopped")]),
        Reader::Unknown(why) => return CliAnswer::refuse(1, format!("{label}: the stop book does not read ({why}); nobody was started. `fleet seat rest SEAT --end` then `fleet seat resume SEAT` starts one by hand")),
    };
    let stopped: Vec<String> = fd::stopped(&book).map(|m| m.seat.clone()).collect();
    let asked = named.clone();
    let seats = match named {
        Some(seats) => seats.into_iter().filter(|s| stopped.contains(s)).collect(),
        None => {
            if let Err(denied) = require_manage(duty, call, "fleet start --all", None) {
                return denied;
            }
            stopped.clone()
        }
    };
    let (seats, denied): (Vec<String>, _) = permitted(duty, call, label, "start", seats);
    if rest.iter().any(|w| w == "--dry-run") {
        let mut lines: Vec<String> = seats.iter().filter_map(|seat| book.members.iter().find(|m| &m.seat == seat)).map(|m| {
            let would = if m.was_resting {
                "was at rest before the stop, and would rest still"
            } else if m.live {
                "would be started"
            } else {
                "was not running before the stop; only its hold would end"
            };
            format!("{}: {would}", m.seat)
        }).collect();
        lines.extend(asked.iter().flatten().filter(|s| !stopped.contains(s)).map(|seat| format!("{seat}: left out: it is not stopped")));
        lines.extend(denied.iter().map(|(seat, why)| format!("{seat}: left out: {why}")));
        lines.push(format!("{label} --dry-run: nothing was changed"));
        return CliAnswer::out(0, lines);
    }
    if seats.is_empty() {
        return match denied.first() {
            Some((_, why)) => CliAnswer::refuse(2, why.clone()),
            None => CliAnswer::out(0, vec![format!("{label}: none of those is stopped")]),
        };
    }
    let hs = DutyHostSettings { global: duty.global(), state_root: duty.state_root() };
    let cfg = match fd::WakeConfig::read(&hs) { Ok(c) => c, Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")) };
    let pending = CliAnswer::out(0, vec![format!("{label}: {} agent(s) are being started, and they were not all up when this answer was due: {}", seats.len(), seats.join(", "))]);
    let req = fd::WakeRequest { by: by.clone(), epoch: None, scope: Some(fd::Scope::Seat(seats.clone())), others_down: None, idle: Vec::new(), dry: false };
    duty.answer_in_time(call.deadline, "fleet", label, pending, move |duty| {
        let ports = DutyWakePorts { duty, by, started_is_running: true };
        match fd::start(&ports, duty.global(), &req, &cfg) {
            Err(why) => CliAnswer::refuse(1, format!("{label}: {why}")),
            Ok(report) => {
                let mut lines: Vec<String> = seats.iter().map(|seat| {
                    let said = if report.woken.contains(seat) {
                        fd::STARTED.to_owned()
                    } else if report.kept_resting.contains(seat) {
                        "was at rest before the stop, and rests still".to_owned()
                    } else if report.dormant.contains(seat) {
                        "was not running before the stop; its hold ended".to_owned()
                    } else {
                        let why = report.held.iter().find(|h| h.seat.as_deref() == Some(seat.as_str())).map_or("stopped again meanwhile", |h| h.why.as_str());
                        format!("could not be started: {why}")
                    };
                    format!("{seat}: {said}")
                }).collect();
                lines.extend(denied.iter().map(|(seat, why)| format!("{seat}: could not be started: {why}")));
                CliAnswer::out(i32::from(!report.held.is_empty() || !denied.is_empty()), lines)
            }
        }
    })
}

/// End at once what runs of one agent, over the stop `fleet seat stop` uses (its pane's process, then whatever it started,
/// by signal), with a short exit bound.
fn cut_one(duty: &crate::duty::SeatsDuty, seat: &str, record: &Map<String, Value>) -> fd::Cut {
    let started = std::time::Instant::now();
    let census = duty.walk_census();
    let pids = crate::relaunchstop::would_end(seat, record, &census, duty.proc_root());
    let doing = if pids.is_empty() { Vec::new() } else { crate::seatmem::what_ends(duty, record, &pids) };
    let had = crate::duty::end_for_stop(duty, seat, record).and_then(|left| match left {
        None => Ok(false),
        Some(left) => match left.into_iter().find(|line| line.contains("(did not end)")) {
            Some(line) => Err(line),
            None => Ok(true),
        },
    });
    fd::Cut { seat: seat.to_owned(), had, took_s: started.elapsed().as_secs_f64(), doing }
}

/// What runs under one of these agents' names, its program included: after the program ended, what it started and
/// nothing above it leads back to. Its own environment names it and this fleet's state folder, as every start sets both. -> (seat, pid, start time, program).
fn of_agents(duty: &crate::duty::SeatsDuty, seats: &[&str]) -> Vec<(String, u32, u64, String)> {
    let root = duty.proc_root();
    // fail-open-allow: with no process list the cut's own census has refused this agent already
    let Ok(listed) = std::fs::read_dir(root) else { return Vec::new() };
    let ours = duty.state_root().to_string_lossy().into_owned();
    let mut found = Vec::new();
    for pid in listed.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok())) {
        if pid == std::process::id() {
            continue;
        }
        let dir = root.join(pid.to_string());
        // fail-open-allow: an environment that does not read is another user's process, which no start of ours made
        let Ok(raw) = std::fs::read(dir.join("environ")) else { continue };
        let env = crate::wake::waiters::env_of(&raw);
        let Some(raw_seat) = env.get("FLEET_CHAT_NAME").filter(|name| !name.is_empty()) else { continue };
        let seat = crate::record::current_name(duty.global(), duty.state_root(), raw_seat.clone());
        if !seats.contains(&seat.as_str()) { continue; }
        if env.get("FLEET_STATE_ROOT") != Some(&ours) {
            continue;
        }
        let Ok((_, born)) = fleetd_infra::proc::process_state_and_starttime(pid) else { continue };
        // fail-open-allow: an unread name is one of a process that is gone, and the start-time check signals none
        let program = std::fs::read_to_string(dir.join("comm")).map(|c| c.trim().to_owned()).unwrap_or_default();
        if SHARED.iter().any(|shared| program.starts_with(shared)) || crate::relaunchstop::is_ssh_control_master(&dir) {
            continue;
        }
        found.push((seat, pid, born, program));
    }
    found
}

/// Ends what [`of_agents`] still finds (by its process group where it leads one) and says so in each agent's cut.
fn end_left_behind(duty: &crate::duty::SeatsDuty, cuts: &mut [fd::Cut]) {
    use fleetd_infra::proc::{signal_verified, SIGKILL, SIGTERM};
    let names: Vec<String> = cuts.iter().map(|c| c.seat.clone()).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let found = of_agents(duty, &names);
    for signal in [SIGTERM, SIGKILL] {
        let still = of_agents(duty, &names);
        if still.is_empty() {
            break;
        }
        let until = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(LEFT_EXIT_S);
        for (_, pid, born, _) in &still {
            // Gone meanwhile, or another process now: the look below decides.
            let _ = signal_verified(*pid, *born, signal);
        }
        for (_, pid, ..) in &still {
            let _ = fleetd_infra::wait::wait_gone(*pid, Some(until.saturating_duration_since(std::time::Instant::now())));
        }
    }
    let still = of_agents(duty, &names);
    for cut in cuts {
        for (_, pid, born, program) in found.iter().filter(|(seat, ..)| *seat == cut.seat) {
            if still.iter().any(|(_, p, b, _)| p == pid && b == born) {
                cut.had = Err(format!("{program} (pid {pid}), which it started, still runs after SIGKILL"));
            } else {
                cut.had = cut.had.clone().map(|_| true);
                cut.doing.push(format!("{program} (pid {pid}), left running by one of its commands"));
            }
        }
    }
}

/// Published helper counts from `<global>/.state/stopguard-slots-<seat>.json` (written by `fleetd-planner`
/// `seatlive.rs`, "THE ONE COUNT"), read in ONE pass over `.state/`.
const SLOTS_MEMO_PREFIX: &str = "stopguard-slots-";
const SLOTS_MEMO_VERSION: i64 = 1;
const SLOTS_MEMO_DEFAULT_S: f64 = 300.0;
const SLOTS_MEMO_MAX_BYTES: u64 = 256 << 10;
const SLOTS_MEMO_FUTURE_SKEW_S: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoCount {
    Count(usize),
    Unread,
}

#[derive(Debug, Default)]
struct PublishedHelpers {
    by_seat: BTreeMap<String, MemoCount>,
    has_any_memo: bool,
}

impl PublishedHelpers {
    #[cfg(test)]
    fn read(global: &std::path::Path, now: f64) -> Self {
        let settings = crate::duty::read_settings_map(global).ok();
        Self::read_with_settings(global, settings.as_ref(), now)
    }

    fn read_with_settings(global: &std::path::Path, settings: Option<&Map<String, Value>>, now: f64) -> Self {
        let mut out = Self::default();
        let window = settings
            .and_then(|m| m.get("stopguard.slots_memo_s").and_then(Value::as_f64))
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(SLOTS_MEMO_DEFAULT_S);
        let dir = global.join(".state");
        let Ok(entries) = std::fs::read_dir(&dir) else { return out };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else { continue };
            let Some(stem) = name.strip_prefix(SLOTS_MEMO_PREFIX).and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            if stem.is_empty() { continue; }
            out.has_any_memo = true;
            let parsed = fleetd_infra::fs::read_no_follow(&entry.path(), SLOTS_MEMO_MAX_BYTES, false)
                .ok()
                .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok());
            let Some(doc) = parsed else {
                out.by_seat.insert(stem.to_owned(), MemoCount::Unread);
                continue;
            };
            let seat = doc.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(stem).to_owned();
            let valid_v = fleetd_infra::json::py_eq_int(doc.get("v"), SLOTS_MEMO_VERSION);
            let fresh_at = doc.get("at").and_then(Value::as_f64).filter(|at| at.is_finite() && (now - *at) >= -SLOTS_MEMO_FUTURE_SKEW_S && (now - *at) < window);
            let count = doc.get("alive").or_else(|| doc.get("running")).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
            let state = if valid_v && fresh_at.is_some() {
                count.map_or(MemoCount::Unread, MemoCount::Count)
            } else {
                MemoCount::Unread
            };
            out.by_seat.insert(seat, state);
        }
        out
    }
}

/// Per member how many helpers its seat runs now: a seat with no process runs none, a live seat reads the
/// published count (`stopguard-slots-<seat>.json`, read once for all seats), and one that cannot be counted
/// (a node's, an unreadable seat record, a stale/missing/corrupt memo) is "unknown", never none.
fn count_helpers_with(
    duty: &crate::duty::SeatsDuty,
    census: &crate::census::Census,
    holders: &Option<crate::wake::relaunch::SessionHolders>,
    records: &BTreeMap<String, Map<String, Value>>,
    unread: &BTreeMap<String, String>,
    members: &mut [fd::Member],
    published_only: bool,
) {
    let settings = crate::duty::read_settings_map(duty.global()).ok();
    let published = PublishedHelpers::read_with_settings(duty.global(), settings.as_ref(), crate::record::now_epoch());
    let guest_words = settings.as_ref().and_then(|m| m.get(crate::duty::GUEST_SESSIONS_KEY));
    for m in members {
        if unread.contains_key(&m.seat)
            || m.rest.as_deref() == Some("held")
            || m.state.as_deref() == Some(crate::state::ELSEWHERE)
            || crate::duty::guest_of(guest_words, duty.global(), &m.seat).is_some()
        {
            m.helpers = Some(json!("unknown"));
            continue;
        }
        let count = records
            .get(&m.seat)
            .filter(|r| crate::census::remote_node(&Value::Object((*r).clone())).is_none())
            .and_then(|record| {
                match crate::wake::relaunch::process_gone_with_holders(&m.seat, record, census, duty.proc_root(), Some(holders)) {
                    crate::wake::relaunch::ProcessGone::Gone => Some(0),
                    crate::wake::relaunch::ProcessGone::Unknown => None,
                    crate::wake::relaunch::ProcessGone::Live => match published.by_seat.get(&m.seat) {
                        Some(MemoCount::Count(n)) => Some(*n),
                        Some(MemoCount::Unread) => None,
                        None if published_only || published.has_any_memo => None,
                        None => duty.helpers_running_with_census(record, census),
                    },
                }
            });
        m.helpers = Some(count.map_or_else(|| json!("unknown"), |n| json!(n)));
    }
}

/// The seat waker's look at a soft phase: its epoch once its drain is due, which is when its time has come, or no
/// helper runs in any of its seats. With no soft phase it reads the one manifest and nothing more.
pub(crate) fn soft_drain_due(duty: &crate::duty::SeatsDuty) -> Option<String> {
    fd::soft_due(duty.global(), crate::record::now_epoch(), |members| {
        let mut members = members.to_vec();
        let census = duty.walk_census_cached();
        let holders = crate::wake::relaunch::SessionHolders::walk(duty.proc_root());
        let (records, unread) = duty.records_with_errors().unwrap_or_default();
        count_helpers_with(duty, &census, &holders, &records, &unread, &mut members, false);
        members.iter().all(|m| m.helpers == Some(json!(0)))
    })
}

/// The drain a due soft phase was asked for, as the line the waker says of it; None when none is due.
pub fn soft_drain_look(duty: &crate::duty::SeatsDuty) -> Option<String> {
    let epoch = soft_drain_due(duty)?;
    let hs = DutyHostSettings { global: duty.global(), state_root: duty.state_root() };
    let done = fd::DrainConfig::read(&hs).and_then(|cfg| {
        let by = match fd::read_latest(duty.global()) { Reader::Read(m) => m.by, _ => "owner".to_owned() };
        let ports = DutyDrainPorts { duty, by, one: OneRead::over(duty, None), dry: false };
        fd::go_on(&ports, duty.global(), &epoch, &cfg)
    });
    duty.invalidate_census_cache();
    Some(done.map_or_else(|why| format!("soft drain {epoch} did not go on: {why}"), |m| std::iter::once(m.drain_summary()).chain(m.cut_lines()).collect::<Vec<_>>().join(" |")))
}

struct DutyDrainPorts<'a> {
    duty: &'a crate::duty::SeatsDuty,
    by: String,
    one: OneRead,
    /// A dry run stops nothing, so [`OneRead`] answers all of it. A stop asks that too: it holds from the one read, and its
    /// cut ([`cut_one`]) reads each agent again.
    dry: bool,
}

type LoadedRecords = (BTreeMap<String, Map<String, Value>>, BTreeMap<String, String>);

/// Every seat's state from one process walk, one register pass, and at most one open-fd walk for session holders.
/// A drain previously walked `/proc/*/fd/*` once per dead seat (~280 walks on the live hub) and walked helpers per
/// live seat, exceeding the 30 s handler deadline.
struct OneRead {
    loaded: Result<LoadedRecords, String>,
    empty_records: BTreeMap<String, Map<String, Value>>,
    empty_unread: BTreeMap<String, String>,
    census: crate::census::Census,
    holders: std::cell::OnceCell<Option<crate::wake::relaunch::SessionHolders>>,
    states: std::cell::RefCell<BTreeMap<String, Result<String, String>>>,
}

impl OneRead {
    fn over(duty: &crate::duty::SeatsDuty, scope: Option<&fd::Scope>) -> Self {
        let loaded = duty.records_with_errors();
        let census = duty.walk_census();
        let mut states = BTreeMap::new();
        if let Ok((records, unread)) = &loaded {
            let scope_norm = scope.and_then(|s| s.normalized().ok());
            let seats: Vec<String> = records
                .iter()
                .filter(|(seat, rec)| match &scope_norm {
                    None => true,
                    Some((field, wants)) => {
                        let cand = if *field == "seat" {
                            seat.as_str()
                        } else {
                            rec.get("family").and_then(Value::as_str).unwrap_or("")
                        };
                        wants.iter().any(|w| w.eq_ignore_ascii_case(cand))
                    }
                })
                .map(|(seat, _)| seat.clone())
                .collect();
            states = duty.verdicts_with_census(&seats, &census, duty.proc_root());
            for (seat, why) in unread {
                states.insert(seat.clone(), Err(format!("seat record did not read: {why}")));
            }
        }
        Self {
            loaded,
            empty_records: BTreeMap::new(),
            empty_unread: BTreeMap::new(),
            census,
            holders: std::cell::OnceCell::new(),
            states: std::cell::RefCell::new(states),
        }
    }

    fn holders(&self, proc_root: &std::path::Path) -> &Option<crate::wake::relaunch::SessionHolders> {
        self.holders.get_or_init(|| crate::wake::relaunch::SessionHolders::walk(proc_root))
    }
}

fn seat_state(word: &str) -> fd::SeatState {
    let retired = matches!(word, crate::state::RETIRED | crate::state::ARCHIVED);
    let dead = retired
        || matches!(
            word,
            crate::state::ASLEEP
                | crate::state::SAVED_ONLY
                | crate::state::CRASHED
                | crate::state::GONE
                | crate::state::PARKED
                | crate::state::ELSEWHERE
        );
    fd::SeatState {
        state: word.to_owned(),
        live: !dead,
        busy: matches!(word, crate::state::WORKING | crate::state::FROZEN | crate::state::STUCK),
        retired,
    }
}

fn process_gone_opt(gone: crate::wake::relaunch::ProcessGone) -> Option<bool> {
    match gone {
        crate::wake::relaunch::ProcessGone::Live => Some(true),
        crate::wake::relaunch::ProcessGone::Gone => Some(false),
        crate::wake::relaunch::ProcessGone::Unknown => None,
    }
}

impl fd::DrainPorts for DutyDrainPorts<'_> {
    fn records(&self) -> Result<BTreeMap<String, Map<String, Value>>, String> {
        if !self.dry {
            return self.duty.records();
        }
        let (records, unread) = self.one.loaded.as_ref().map_err(Clone::clone)?;
        let mut all = records.clone();
        for seat in unread.keys() {
            all.entry(seat.clone()).or_default();
        }
        Ok(all)
    }

    fn state(&self, seat: &str) -> Result<fd::SeatState, String> {
        let with_unknown_gone = |mut read: fd::SeatState| -> fd::SeatState {
            if read.state == crate::state::UNKNOWN {
                let gone = self.one.loaded.as_ref().ok().and_then(|(records, _)| records.get(seat)).is_some_and(|rec| {
                    crate::wake::relaunch::process_gone_with_holders(
                        seat,
                        rec,
                        &self.one.census,
                        self.duty.proc_root(),
                        Some(self.one.holders(self.duty.proc_root())),
                    ) == crate::wake::relaunch::ProcessGone::Gone
                });
                if gone {
                    read.live = false;
                }
            }
            read
        };
        if self.dry {
            let read = self.one.states.borrow().get(seat).cloned();
            return read.unwrap_or_else(|| Err("no seat record".to_owned())).map(|word| with_unknown_gone(seat_state(&word)));
        }
        // Live: the one read answers a seat with no process, once. A seat that runs, and every later look (the one right
        // before a stop above all), is read fresh, since a turn may have started meanwhile.
        if let Some(Ok(word)) = self.one.states.borrow_mut().remove(seat) {
            let read = with_unknown_gone(seat_state(&word));
            if !read.live {
                return Ok(read);
            }
        }
        let (v, facts) = self.duty.verdict_with_fresh_panes(seat)?;
        let mut read = seat_state(v.state);
        if v.state == crate::state::UNKNOWN && facts.program == crate::Fact::word(crate::state::NOT_RUNNING) {
            read.live = false;
        }
        Ok(read)
    }

    fn rest(&self, seat: &str) -> Reader<RestRecord> {
        crate::wake::read::rest_record(self.duty.global(), seat)
    }

    fn mark_rest(&self, seat: &str, because: &str, until: Option<f64>, epoch: &str) -> Result<RestRecord, String> {
        let at = crate::record::now_epoch();
        let mut extra = Map::new();
        extra.insert(fd::DRAIN_REST_FIELD.into(), json!({"epoch": epoch}));
        if epoch.starts_with("stop-") {
            extra.insert(fd::STOP_REST_FIELD.into(), json!(true));
        }
        let rec = crate::wake::rest::mark_with(self.duty.global(), seat, because, &self.by, "integrator", until, at, extra)?;
        let _ = crate::notes::leave_rest(self.duty.global(), seat, &self.by, because, at);
        Ok(rec)
    }

    fn is_live(&self, seat: &str, record: &Map<String, Value>) -> Option<bool> {
        if self.dry {
            return process_gone_opt(crate::wake::relaunch::process_gone_with_holders(
                seat,
                record,
                &self.one.census,
                self.duty.proc_root(),
                Some(self.one.holders(self.duty.proc_root())),
            ));
        }
        let walked = self.duty.walk_census();
        process_gone_opt(crate::wake::relaunch::process_gone(seat, record, &walked, self.duty.proc_root()))
    }

    fn send_exit(&self, seat: &str, record: &Map<String, Value>) -> Result<(), String> {
        self.duty.send_seat_exit(seat, record)
    }

    fn confirm_exit_dialog(&self, seat: &str, record: &Map<String, Value>, step_s: f64) -> bool {
        self.duty.confirm_seat_exit_dialog(seat, record, step_s)
    }

    fn cut_helpers(&self, seat: &str) -> Vec<String> {
        use crate::helperdoor::Fate;
        let door = crate::helperdoor::read(&self.duty.state_root().join("seats"), seat);
        let cut = door.into_iter().flat_map(|d| d.helpers).filter(|h| matches!(h.fate, Fate::Running | Fate::Cut));
        cut.map(|h| format!("{} ({})", h.what, h.id)).collect()
    }

    fn tell_cut(&self, seat: &str, record: &Map<String, Value>, left: &[String]) {
        crate::duty::cuts::owed_stop(self.duty, seat, record, "fleet fleet drain", &self.by, left, "fleet fleet wake", false);
    }

    fn cut_all(&self, seats: &[(String, Map<String, Value>)]) -> Vec<fd::Cut> {
        // An agent with no process and no pane of its own costs no walk of its own.
        let panes = self.duty.read_panes().unwrap_or_default();
        let gone = |seat: &str, record: &Map<String, Value>| {
            let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
            self.is_live(seat, record) == Some(false) && !panes.iter().any(|p| Some(p.handle.as_str()) == handle)
        };
        let (gone, seats): (Vec<_>, Vec<_>) = seats.iter().cloned().partition(|(seat, record)| gone(seat, record));
        let mut cuts: Vec<fd::Cut> = gone.into_iter().map(|(seat, _)| fd::Cut { seat, had: Ok(false), took_s: 0.0, doing: Vec::new() }).collect();
        let quick: Vec<crate::duty::SeatsDuty> = seats.iter().map(|_| {
            let mut duty = self.duty.sibling();
            duty.timings.relaunch_now_exit_s = Some(duty.timings.relaunch_now_exit_s.map_or(CUT_EXIT_S, |s| s.min(CUT_EXIT_S)));
            duty
        }).collect();
        cuts.extend(std::thread::scope(|scope| {
            let running: Vec<_> = quick.iter().zip(&seats).map(|(duty, (seat, record))| (seat, scope.spawn(move || cut_one(duty, seat, record)))).collect();
            running.into_iter().map(|(seat, handle)| handle.join().unwrap_or_else(|_| fd::Cut { seat: seat.clone(), had: Err("its cut did not report".to_owned()), took_s: 0.0, doing: Vec::new() })).collect::<Vec<_>>()
        }));
        end_left_behind(self.duty, &mut cuts);
        cuts
    }

    fn boot_id(&self) -> Option<String> {
        crate::waketick::host_boot_id()
    }

    fn now(&self) -> f64 {
        crate::record::now_epoch()
    }

    fn sleep(&self, seconds: f64) {
        std::thread::sleep(fleetd_infra::time::safe_duration_secs(seconds.max(SLEEP_FLOOR_S)));
    }
}

struct DutyWakePorts<'a> {
    duty: &'a crate::duty::SeatsDuty,
    by: String,
    started_is_running: bool,
}

impl fd::WakePorts for DutyWakePorts<'_> {
    fn recut(&self, seat: &str) {
        if let Ok(Some(record)) = self.duty.register().get_map(seat) {
            let _ = cut_one(self.duty, seat, &record);
            self.duty.invalidate_census_cache();
        }
    }

    fn rest(&self, seat: &str) -> Reader<RestRecord> {
        crate::wake::read::rest_record(self.duty.global(), seat)
    }

    fn mark_rest(&self, seat: &str, because: &str, until: Option<f64>) -> Result<RestRecord, String> {
        let at = crate::record::now_epoch();
        let rec = crate::wake::rest::mark_with(self.duty.global(), seat, because, &self.by, "integrator", until, at, Map::new())?;
        let _ = crate::notes::leave_rest(self.duty.global(), seat, &self.by, because, at);
        Ok(rec)
    }

    fn end_rest(&self, seat: &str, because: &str) -> Result<(), String> {
        self.duty.rest_end(seat, &self.by, "integrator", Some(because), crate::record::now_epoch())?;
        let _ = crate::notes::forget_rest(self.duty.global(), seat);
        Ok(())
    }

    fn desired_down(&self, seat: &str) -> Result<Option<String>, String> {
        let record = self.duty.register().get_map(seat).map_err(|e| format!("register unreadable for {seat}: {e}"))?;
        Ok(record.as_ref().and_then(crate::wake::rest::down_of).map(|d| crate::wake::rest::describe_down(&d)))
    }

    fn headless(&self, seat: &str, member: &fd::Member) -> bool {
        if member.pane_host.as_deref() == Some("headless") {
            return true;
        }
        self.duty
            .register()
            .get_map(seat)
            .ok()
            .flatten()
            .and_then(|r| r.get("pane_host").and_then(Value::as_str).map(|h| h == "headless"))
            .unwrap_or(false)
    }

    fn is_live(&self, seat: &str) -> Option<bool> {
        let record = self.duty.register().get_map(seat).ok()??;
        let census = self.duty.walk_census();
        match crate::wake::relaunch::process_gone(seat, &record, &census, self.duty.proc_root()) {
            crate::wake::relaunch::ProcessGone::Live => Some(true),
            crate::wake::relaunch::ProcessGone::Gone => Some(false),
            crate::wake::relaunch::ProcessGone::Unknown => None,
        }
    }

    fn resume(&self, seat: &str, idle: bool) -> Result<String, String> {
        // Its start went in and only the record did not take it: no failed start (as expertwake.rs reads it); `verify` looks next.
        self.duty.wake_resume_as_kernel(seat, idle).or_else(|why| if why.contains("IS RUNNING in ") { Ok(why) } else { Err(why) })
    }

    fn verify(&self, seat: &str, idle: bool) -> Result<(), String> {
        let (v, facts) = self.duty.verdict(seat)?;
        if facts.program != crate::Fact::word(crate::state::RUNNING) {
            return Err(format!("{seat} reads {}: no live process observed after resume", v.state));
        }
        // `fleet start` asks only that its program runs: not every program arms a chat waiter.
        if !idle && !self.started_is_running {
            let proc = crate::census::RealProc { root: self.duty.proc_root().to_path_buf() };
            match crate::census::seat_waiter_with_lazy_options(&proc, Some(self.duty.global()), seat, || self.duty.walk_options()) {
                Ok(Some(_)) => {}
                Ok(None) => return Err(format!("{seat}: its chat waiter is not armed (census seat_waiter_with_lazy_options)")),
                Err(e) => return Err(format!("{seat}: whether its chat waiter is armed is UNKNOWN ({e})")),
            }
        }
        Ok(())
    }

    fn now(&self) -> f64 {
        crate::record::now_epoch()
    }

    fn sleep(&self, seconds: f64) {
        std::thread::sleep(fleetd_infra::time::safe_duration_secs(seconds.max(SLEEP_FLOOR_S)));
    }
}

/// Default reboot command; formerly `fleet_reboot.command`.
const REBOOT_COMMAND: &[&str] = &["systemctl", "reboot"];

fn reboot_plan(_duty: &crate::duty::SeatsDuty) -> CliAnswer {
    const REBOOT_TIMEOUT_S: f64 = 60.0;
    const REBOOT_DRAIN_UNTIL: &str = "3h";
    CliAnswer::refuse(
        1,
        format!(
            "fleet fleet reboot-plan: not in fleet 0.1 yet. The command `fleet reboot --apply` would run \"{}\" (up to {}s, drain until {}).",
            REBOOT_COMMAND.join(" "),
            REBOOT_TIMEOUT_S,
            REBOOT_DRAIN_UNTIL,
        ),
    )
}

#[cfg(test)]
mod one_walk_tests {
    use super::*;

    /// transcript readers, keep read-write transcripts and presence locks) in a single /proc pass.
    #[test]
    fn session_holders_walk_matches_per_seat_scan_for_jsonl_and_presence_locks() {
        let dir = std::env::temp_dir().join(format!("fleet-session-holders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proc_root = dir.join("proc");
        // PID 101 holds sess-a.jsonl read-write (O_RDWR = 0o2), PID 102 holds sess-a.jsonl read-only (O_RDONLY = 0o0),
        // PID 103 holds /presence/sess-b.lock read-only (presence locks count regardless of mode).
        for pid in [101, 102, 103] {
            std::fs::create_dir_all(proc_root.join(format!("{pid}/fd"))).unwrap();
            std::fs::create_dir_all(proc_root.join(format!("{pid}/fdinfo"))).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("/tmp/sess-a.jsonl", proc_root.join("101/fd/3")).unwrap();
            std::fs::write(proc_root.join("101/fdinfo/3"), "pos:\t0\nflags:\t0100002\n").unwrap();
            symlink("/tmp/sess-a.jsonl", proc_root.join("102/fd/3")).unwrap();
            std::fs::write(proc_root.join("102/fdinfo/3"), "pos:\t0\nflags:\t0100000\n").unwrap();
            symlink("/tmp/presence/sess-b.lock", proc_root.join("103/fd/4")).unwrap();
            std::fs::write(proc_root.join("103/fdinfo/4"), "pos:\t0\nflags:\t0100000\n").unwrap();
        }
        let walked = crate::wake::relaunch::SessionHolders::walk(&proc_root).expect("walked");
        for sess in ["sess-a", "sess-b", "sess-none"] {
            let rec = json!({"session": sess}).as_object().unwrap().clone();
            let one = walked.holders_of(&rec);
            let direct = crate::wake::relaunch::session_holders(&rec, &proc_root).expect("direct");
            assert_eq!(one, direct, "mismatch for {sess}");
        }
        let rec_a = json!({"session": "sess-a"}).as_object().unwrap().clone();
        assert_eq!(walked.holders_of(&rec_a).into_iter().collect::<Vec<_>>(), vec![101]);
        let rec_b = json!({"session": "sess-b"}).as_object().unwrap().clone();
        assert_eq!(walked.holders_of(&rec_b).into_iter().collect::<Vec<_>>(), vec![103]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn published_helpers_reads_fresh_memos_and_marks_stale_or_corrupt_unread() {
        let dir = std::env::temp_dir().join(format!("fleet-pub-helpers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let now = 1_750_000_000.0;
        std::fs::write(
            state.join("stopguard-slots-fresh.json"),
            json!({"v": 1, "seat": "fresh", "at": now - 15.0, "running": 3, "alive": 3}).to_string(),
        )
        .unwrap();
        std::fs::write(
            state.join("stopguard-slots-stale.json"),
            json!({"v": 1, "seat": "stale", "at": now - 600.0, "running": 0, "alive": 0}).to_string(),
        )
        .unwrap();
        std::fs::write(state.join("stopguard-slots-corrupt.json"), "{bad").unwrap();
        let got = PublishedHelpers::read(&dir, now);
        assert!(got.has_any_memo);
        assert_eq!(got.by_seat.get("fresh"), Some(&MemoCount::Count(3)));
        assert_eq!(got.by_seat.get("stale"), Some(&MemoCount::Unread));
        assert_eq!(got.by_seat.get("corrupt"), Some(&MemoCount::Unread));
        assert_eq!(got.by_seat.get("missing"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renamed_agent_of_agents_finds_processes_with_old_chat_name() {
        let dir = std::env::temp_dir().join(format!("fleet-of-agents-renamed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::write(
            global.join(".state/actors.json"),
            r#"{"by_name":{"old-cut":"a1"},"actors":{"a1":{"canonical_name":"new-cut"}}}"#,
        ).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .env("FLEET_CHAT_NAME", "old-cut")
            .env("FLEET_STATE_ROOT", &state_root)
            .spawn()
            .unwrap();
        let cpid = child.id();
        let duty = crate::duty::SeatsDuty::new(&global, &state_root, None);
        let found = of_agents(&duty, &["new-cut"]);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            found.iter().any(|(seat, p, _, _)| seat == "new-cut" && *p == cpid),
            "of_agents missed renamed seat's child process: {found:?}"
        );
    }

    #[test]
    fn of_agents_spares_gpg_agent_and_ssh_control_master() {
        if !std::path::Path::new("/proc/self/environ").exists() { return; }
        use std::os::unix::fs::PermissionsExt;
        // Ended on drop, so a wait or a later spawn that panics leaves no child waiting on the pipe for good.
        struct Ended(std::process::Child);
        impl Drop for Ended {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = std::env::temp_dir().join(format!("fleet-of-agents-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(&state_root).unwrap();
        let pipe = dir.join("pipe");
        assert!(std::process::Command::new("/usr/bin/mkfifo").arg(&pipe).status().unwrap().success());
        let gpg = dir.join("gpg-agent");
        std::fs::write(&gpg, "#!/bin/sh\nread -r _ <\"$1\"\n").unwrap();
        std::fs::set_permissions(&gpg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let gpg_child = Ended(std::process::Command::new(&gpg)
            .arg(&pipe)
            .env("FLEET_CHAT_NAME", "cut-shared")
            .env("FLEET_STATE_ROOT", &state_root)
            .spawn()
            .unwrap());
        // Simulate OpenSSH ControlMaster's setproctitle("ssh: /tmp/cm [mux]") by argv[0] of a shell that waits by itself:
        // uutils' sleep refuses a name that is not its own.
        let mux_child = Ended(std::os::unix::process::CommandExt::arg0(&mut std::process::Command::new("bash"), "ssh: /tmp/cm [mux]")
            .args(["-c", "read -r _ <\"$0\""])
            .arg(&pipe)
            .env("FLEET_CHAT_NAME", "cut-shared")
            .env("FLEET_STATE_ROOT", &state_root)
            .spawn()
            .unwrap());
        let plain_child = Ended(std::process::Command::new("sleep")
            .arg("30")
            .env("FLEET_CHAT_NAME", "cut-shared")
            .env("FLEET_STATE_ROOT", &state_root)
            .spawn()
            .unwrap());
        let (gpg_pid, mux_pid, plain_pid) = (gpg_child.0.id(), mux_child.0.id(), plain_child.0.id());
        crate::testwait::until("fake gpg-agent runs", || {
            std::fs::read_to_string(format!("/proc/{gpg_pid}/comm")).is_ok_and(|c| c.trim_end() == "gpg-agent").then_some(())
        });
        crate::testwait::until("fake ssh mux runs", || {
            std::fs::read(format!("/proc/{mux_pid}/cmdline")).is_ok_and(|c| c.starts_with(b"ssh:")).then_some(())
        });
        // spawn() returns inside the exec: until the program is laid out its environment reads empty, and of_agents passes it by.
        crate::testwait::until("plain child runs", || {
            std::fs::read(format!("/proc/{plain_pid}/environ")).is_ok_and(|e| e.windows(10).any(|w| w == b"cut-shared")).then_some(())
        });
        let duty = crate::duty::SeatsDuty::new(&global, &state_root, None);
        let found = of_agents(&duty, &["cut-shared"]);
        drop((gpg_child, mux_child, plain_child));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!found.iter().any(|(_, p, _, _)| *p == gpg_pid), "of_agents must spare gpg-agent: {found:?}");
        assert!(!found.iter().any(|(_, p, _, _)| *p == mux_pid), "of_agents must spare ssh ControlMaster: {found:?}");
        assert!(found.iter().any(|(_, p, _, _)| *p == plain_pid), "of_agents must still find plain child: {found:?}");
    }
}
