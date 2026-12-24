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
const DRAIN_USAGE: &str = "usage: fleet fleet drain [--because TEXT] [--until T] [--seat S]... [--family F]... [--dry-run] [--json] [--status]";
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
        Reader::Read(m) => {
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
    let until = match until_word {
        Some(word) => match crate::lifecycle::parse_until(&word, now) {
            (Some(ts), None) => Some(ts),
            (_, why) => return CliAnswer::refuse(2, format!("fleet fleet drain: {}", why.unwrap_or_else(|| "invalid --until".to_owned()))),
        },
        None => None,
    };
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
    let ports = DutyDrainPorts { duty, by: by.clone(), one: OneRead::over(duty), dry };
    let req = fd::DrainRequest { by, because, until, scope, dry };
    match fd::drain(&ports, duty.global(), &req, &cfg) {
        Ok(manifest) => {
            let rc = if manifest.held.is_empty() { 0 } else { 1 };
            if json_mode {
                let mut ans = json_answer(&json!(manifest));
                ans.rc = rc;
                ans
            } else {
                CliAnswer::out(rc, vec![manifest.drain_summary()])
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

struct DutyDrainPorts<'a> {
    duty: &'a crate::duty::SeatsDuty,
    by: String,
    one: OneRead,
    /// A dry run stops nothing, so [`OneRead`] answers all of it.
    dry: bool,
}

/// Every seat's state from one process walk and one pass over the shared files. A drain asked each seat alone (a walk, the
/// beacon index and the pane list again for every one): 158 seats, most of them long gone, cost 38 CPU seconds and passed
/// the front's 30 s handler deadline, so a drain could not even be rehearsed.
struct OneRead {
    census: crate::census::Census,
    states: std::cell::RefCell<BTreeMap<String, Result<String, String>>>,
}

impl OneRead {
    fn over(duty: &crate::duty::SeatsDuty) -> Self {
        let seats: Vec<String> = duty.records().map(|r| r.into_keys().collect()).unwrap_or_default();
        let census = duty.walk_census();
        let states = duty.verdicts_with_census(&seats, &census, duty.proc_root());
        Self { census, states: std::cell::RefCell::new(states) }
    }
}

fn seat_state(word: &str) -> fd::SeatState {
    let dead = matches!(
        word,
        crate::state::ASLEEP | crate::state::SAVED_ONLY | crate::state::CRASHED | crate::state::GONE | crate::state::RETIRED
    );
    fd::SeatState {
        state: word.to_owned(),
        live: !dead,
        busy: matches!(word, crate::state::WORKING | crate::state::FROZEN | crate::state::STUCK),
        retired: word == crate::state::RETIRED,
    }
}

impl fd::DrainPorts for DutyDrainPorts<'_> {
    fn records(&self) -> Result<BTreeMap<String, Map<String, Value>>, String> {
        self.duty.records()
    }

    fn state(&self, seat: &str) -> Result<fd::SeatState, String> {
        if self.dry {
            let read = self.one.states.borrow().get(seat).cloned();
            return read.unwrap_or_else(|| Err("no seat record".to_owned())).map(|word| seat_state(&word));
        }
        // Live: the one read answers a seat with no process, once. A seat that runs, and every later look (the one right
        // before a stop above all), is read fresh, since a turn may have started meanwhile.
        if let Some(Ok(word)) = self.one.states.borrow_mut().remove(seat) {
            let read = seat_state(&word);
            if !read.live {
                return Ok(read);
            }
        }
        let (v, _) = self.duty.verdict_with_fresh_panes(seat)?;
        Ok(seat_state(v.state))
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
        let walked;
        let census = if self.dry {
            &self.one.census
        } else {
            walked = self.duty.walk_census();
            &walked
        };
        match crate::wake::relaunch::process_gone(seat, record, census, self.duty.proc_root()) {
            crate::wake::relaunch::ProcessGone::Live => Some(true),
            crate::wake::relaunch::ProcessGone::Gone => Some(false),
            crate::wake::relaunch::ProcessGone::Unknown => None,
        }
    }

    fn send_exit(&self, seat: &str, record: &Map<String, Value>) -> Result<(), String> {
        self.duty.send_seat_exit(seat, record)
    }

    fn confirm_exit_dialog(&self, seat: &str, record: &Map<String, Value>, step_s: f64) -> bool {
        self.duty.confirm_seat_exit_dialog(seat, record, step_s)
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
