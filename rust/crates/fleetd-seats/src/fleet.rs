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
const DRAIN_USAGE: &str = "usage: fleet fleet drain [--because TEXT] [--until T] [--soft-until T] [--seat S]... [--family F]... [--dry-run] [--json] [--status]\n--soft-until T: from now no seat of the scope starts a new helper and running ones go on; the drain comes when none runs, at T at the latest. `fleet fleet wake` calls it off.";
const WAKE_USAGE: &str = "usage: fleet fleet wake [--epoch E] [--seat S]... [--family F]... [--others-stay-down TEXT] [--idle S]... [--dry-run] [--json] [--status]";

/// Whether `fleet fleet <rest...>` writes state (drain or wake without `--dry-run`, `--status`, or help).
pub fn writes<S: AsRef<str>>(rest: &[S]) -> bool {
    match rest.first().map(AsRef::as_ref) {
        Some("drain" | "wake") => !rest[1..].iter().any(|w| matches!(w.as_ref(), "--dry-run" | "--status" | "--help" | "-h")),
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
    let time = |word: Option<String>, flag: &str| match word {
        Some(word) => match crate::lifecycle::parse_until(&word, now) {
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
    let ports = DutyWakePorts { duty, by: by.clone() };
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
    /// A dry run stops nothing, so [`OneRead`] answers all of it.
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
}

impl fd::WakePorts for DutyWakePorts<'_> {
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
        self.duty.wake_resume_as_kernel(seat, idle)
    }

    fn verify(&self, seat: &str, idle: bool) -> Result<(), String> {
        let (v, facts) = self.duty.verdict(seat)?;
        if facts.program != crate::Fact::word(crate::state::RUNNING) {
            return Err(format!("{seat} reads {}: no live process observed after resume", v.state));
        }
        if !idle {
            let proc = crate::census::RealProc { root: self.duty.proc_root().to_path_buf() };
            match crate::census::seat_waiter_with_lazy_options(&proc, Some(self.duty.global()), seat, || self.duty.walk_options()) {
                Ok(Some(_)) => {}
                Ok(None) => return Err(format!("{seat}: its chat waiter is not armed (census seat_waiter)")),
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

/// Validate `fleet_reboot.drain_until`: an ISO-8601 UTC instant or `<N><s|m|h|d>` with N > 0.
fn valid_drain_until(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if fleetd_infra::time::UtcTimestamp::parse_iso_utc(s).is_some() {
        return true;
    }
    let Some(unit) = s.as_bytes().last().copied() else {
        return false;
    };
    if !matches!(unit, b's' | b'm' | b'h' | b'd') {
        return false;
    }
    let digits = &s[..s.len() - 1];
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && digits.parse::<u64>().is_ok_and(|n| n > 0)
}

fn reboot_plan(duty: &crate::duty::SeatsDuty) -> CliAnswer {
    let key = "fleet_reboot.command";
    let timeout_key = "fleet_reboot.command_timeout_s";
    let drain_key = "fleet_reboot.drain_until";
    let settings = crate::duty::read_settings_map(duty.global()).unwrap_or_default();
    let cmd = settings.get(key).cloned().unwrap_or_else(|| json!(["systemctl", "reboot"]));
    let words = match cmd.as_array() {
        Some(arr) if !arr.is_empty() => {
            let all_valid = arr.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty()));
            if all_valid {
                arr.iter().filter_map(|v| v.as_str()).map(str::to_owned).collect::<Vec<_>>()
            } else {
                return CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. {key} is empty or malformed"));
            }
        }
        _ => {
            return CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. {key} is empty or malformed"));
        }
    };
    let timeout = settings.get(timeout_key).cloned().unwrap_or_else(|| json!(60.0));
    let seconds = match timeout.as_f64() {
        Some(t) if t.is_finite() && t > 0.0 => t,
        _ => {
            return CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. {timeout_key} is UNKNOWN"));
        }
    };
    let drain_until = settings.get(drain_key).cloned().unwrap_or_else(|| json!("3h"));
    let drain_str = match drain_until.as_str().filter(|s| valid_drain_until(s)) {
        Some(s) => s.trim().to_owned(),
        None => {
            return CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. {drain_key} is UNKNOWN"));
        }
    };
    CliAnswer::refuse(
        1,
        format!(
            "fleet fleet reboot-plan: not in fleet 0.1 yet. The command `fleet reboot --apply` would run \"{}\" ({}, up to {}s per {}, drain until {} per {}).",
            words.join(" "),
            key,
            seconds,
            timeout_key,
            drain_str,
            drain_key
        ),
    )
}

#[cfg(test)]
mod one_walk_tests {
    use super::*;

    /// danger: false-green: SessionHolders::walk must match per-seat session_holders bit-for-bit (skip read-only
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

    /// danger: false-green: stale or corrupt stopguard-slots memos must read as unread/unknown, never 0 helpers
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
}
