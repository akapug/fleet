//! BURN_TO_RESET: a per-login capacity mode (task/13677, owner 12-07 1:10am PT: "we really want to burn them as fast as we
//! can without walling seats on them ... get their weekly's to 100% asap, so i can use their resets, at which point we can
//! set a sustainable high burn pace for them"). It replaces the lead's hand loop of that night: every 20 minutes read
//! `fleet creds`, lower a hot login's seats with `fleet capacity set`, put caps back at the window reset, wake the seats
//! the wall stopped.
//!
//! `decide` is the whole policy and pure: one login's reading (5h used, minutes to its reset, week used, hours to its
//! reset), its seats (share weight, running helpers, the door's cap now), how long the hub has read calm and what the last
//! pass held; out come each seat's cap, the no-new-agents flag, the seats owed a wake row and the one owner notice. `judge`
//! runs it inside the capacity probe (probe.rs, every `capacity.probe_interval_s`) for each word of
//! `capacity.burn_to_reset.logins`; the probe writes each cap through `fleet capacity set`'s door with the premise
//! `burn-to-reset-<login>`. What a pass held lives in `capacity.burn_to_reset.state_file`. No login word, no act: the mode
//! is off by default, and a word that ends leaves its seats' words removed by the next pass.
//!
//! The rules (each number a `capacity.burn_to_reset.*` setting):
//! - a HOLD stops new agents (cap 0: the door refuses a spawn, running helpers finish): the week full (`week_full_pct`),
//!   else the 5h window at `stop_5h_pct` (owner 1:27am PT: 80), else, once the owner's reset opened a new week, the week
//!   ahead of its even pace to the natural reset by more than `pace_slack_pct`;
//! - a hold's end restores the caps that stood when it began (never above the seat's share), and every seat of the login
//!   is owed a wake row when the hold was the full week or a window that reached `wall_5h_pct`: a seat stopped by its
//!   wall does not restart by itself (MEASURED 12-07: three seats hit the 5h window and sat idle past its reset);
//! - out of a hold, a seat over its share is lowered at once, and one under it is raised by `raise_step` only while the
//!   hub's load5 has read under `calm_load5` for `calm_s`;
//! - a login's lanes are split over its seats by weight, largest remainder (`words::split`); a seat's `/w` is its share;
//! - the full week sends one owner notice (the banked reset is his button); a week read `reset_drop_pct` under the full mark
//!   after that notice is his reset, and the pace phase runs from there to the natural reset.

use crate::capacity::{Inputs, Limit};
use crate::clock::Clock;
use crate::settings::Settings;
use crate::Verb;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// The login words: `<login>=<lanes>:seats=<seat>[/<w>]+...[:valid_until=YYYY-MM-DD]`.
pub const LOGINS_KEY: &str = "capacity.burn_to_reset.logins";
/// The premise every cap word this mode writes carries, then the login's slug.
pub const PREMISE: &str = "burn-to-reset-";

/// The rules' numbers, each a setting with its shipped default (settings.rs).
#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub stop_5h_pct: f64,
    pub wall_5h_pct: f64,
    pub week_full_pct: f64,
    pub reset_drop_pct: f64,
    pub pace_slack_pct: f64,
    pub raise_step: u64,
    pub calm_load5: f64,
    pub calm_s: f64,
}

impl Knobs {
    /// The knobs, or the first key that does not read as a number (the pass then judges nothing).
    pub fn of(s: &Settings) -> Result<Knobs, String> {
        let n = |k: &str| {
            let key = format!("capacity.burn_to_reset.{k}");
            s.number(&key).filter(|v| v.is_finite() && *v >= 0.0).ok_or_else(|| format!("{key} does not read as a number >= 0"))
        };
        Ok(Knobs {
            stop_5h_pct: n("stop_5h_pct")?,
            wall_5h_pct: n("wall_5h_pct")?,
            week_full_pct: n("week_full_pct")?,
            reset_drop_pct: n("reset_drop_pct")?,
            pace_slack_pct: n("pace_slack_pct")?,
            raise_step: n("raise_step")? as u64,
            calm_load5: n("calm_load5")?,
            calm_s: n("calm_s")?,
        })
    }
}

/// One login's reading: used percents and the time to each window's reset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub five_h_pct: f64,
    pub five_h_reset_min: f64,
    pub week_pct: f64,
    pub week_reset_h: f64,
}

/// One seat of the login as this pass reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct SeatNow {
    pub name: String,
    /// Its share weight (1 unless the word says `/w`).
    pub weight: u64,
    /// Its running helpers from its fresh free-slots memo; None when no fresh memo reads.
    pub running: Option<u64>,
    /// The cap the door judges it at now.
    pub cap: Limit,
}

/// A stop a pass put on the login's seats, and what to put back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hold {
    /// `week`, `wall` or `pace`.
    pub why: String,
    pub since: f64,
    /// Each seat's cap when the hold began.
    pub before: BTreeMap<String, u64>,
    /// The highest 5h percent read while it held.
    pub peak_5h_pct: f64,
}

/// A wake row owed to a seat until a tell delivers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Wake {
    pub seat: String,
    pub key: String,
    pub text: String,
}

/// What one login's passes carry from one to the next.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Held {
    #[serde(default)]
    pub hold: Option<Hold>,
    /// When the full-week notice was raised (cleared by the owner's reset).
    #[serde(default)]
    pub noticed_at: Option<f64>,
    /// The pace phase: from the owner's reset to the natural one.
    #[serde(default)]
    pub pace_from: Option<f64>,
    #[serde(default)]
    pub pace_until: Option<f64>,
    #[serde(default)]
    pub wake_owed: Vec<Wake>,
    #[serde(default)]
    pub notice_owed: Option<String>,
}

/// One seat's cap as decided: None leaves the standing cap (its reading did not read).
#[derive(Clone, Debug, PartialEq)]
pub struct SeatCap {
    pub seat: String,
    pub cap: Option<u64>,
    pub why: String,
}

/// `decide`'s answer for one login.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    /// `WEEK_FULL`, `WALL`, `PACE_HOLD`, `PACE` or `BURN`.
    pub phase: &'static str,
    pub no_new_agents: bool,
    pub caps: Vec<SeatCap>,
    /// The seats this pass newly owes a wake row (the held list carries every one not yet delivered).
    pub wake: Vec<String>,
    /// The owner notice this pass raised (at most one per full week).
    pub notice: Option<String>,
    pub held: Held,
    pub why: String,
}

fn pct(v: f64) -> String {
    crate::stated::g((v * 10.0).round() / 10.0)
}

/// THE policy for one login (module doc): pure, every input named, nothing read.
#[allow(clippy::too_many_arguments)]
pub fn decide(now: f64, login: &str, r: &Reading, seats: &[SeatNow], lanes: u64, k: &Knobs, calm_for_s: Option<f64>, held: &Held) -> Decision {
    let mut h = held.clone();
    // A window whose reset has passed reads empty, whatever its last reading said.
    let five = if r.five_h_reset_min <= 0.0 { 0.0 } else { r.five_h_pct };
    let week_reset_at = now + r.week_reset_h * 3600.0;
    if h.pace_until.is_some_and(|until| now >= until) {
        h.pace_from = None;
        h.pace_until = None;
    }
    // The owner's reset: a noticed full week now reads well under the full mark.
    if h.noticed_at.is_some() && r.week_pct <= k.week_full_pct - k.reset_drop_pct {
        h.noticed_at = None;
        h.pace_from = Some(now);
        h.pace_until = Some(week_reset_at);
    }
    let line = h.pace_from.map(|from| (100.0 * (now - from) / (week_reset_at - from).max(1.0)).clamp(0.0, 100.0));
    let said = format!("5h {}% (resets in {}), week {}% (resets in {})", pct(five), crate::pools::span(r.five_h_reset_min * 60.0),
                       pct(r.week_pct), crate::pools::span(r.week_reset_h * 3600.0));
    let want: Option<(&str, &'static str, String)> = if r.week_pct >= k.week_full_pct {
        Some(("week", "WEEK_FULL", format!("the week is full (>= {}%)", pct(k.week_full_pct))))
    } else if five >= k.stop_5h_pct {
        Some(("wall", "WALL", format!("the 5h window is at {}% (stop at {}%)", pct(five), pct(k.stop_5h_pct))))
    } else {
        line.filter(|l| r.week_pct > l + k.pace_slack_pct)
            .map(|l| ("pace", "PACE_HOLD", format!("the week is ahead of its even pace to the natural reset ({}% > {}% + {}%)", pct(r.week_pct), pct(l), pct(k.pace_slack_pct))))
    };
    let weights: Vec<(String, u64)> = seats.iter().map(|s| (s.name.clone(), s.weight)).collect();
    let share: BTreeMap<String, u64> = crate::words::split(lanes, &weights).into_iter().collect();
    let target = |s: &SeatNow| share.get(&s.name).copied().unwrap_or(0);
    let lanes_now = |s: &SeatNow| match s.cap {
        Limit::Lanes(n) => Some(n),
        _ => None,
    };
    let mut caps = Vec::new();
    let mut wake = Vec::new();
    let (phase, why): (&'static str, String) = match (want, h.hold.take()) {
        (Some((kind, word, because)), prior) => {
            let before = match &prior {
                Some(p) => p.before.clone(),
                None => seats.iter().map(|s| (s.name.clone(), lanes_now(s).unwrap_or_else(|| target(s)))).collect(),
            };
            let peak = prior.as_ref().map_or(five, |p| p.peak_5h_pct.max(five));
            let since = prior.as_ref().map_or(now, |p| p.since);
            h.hold = Some(Hold { why: kind.to_owned(), since, before, peak_5h_pct: peak });
            for s in seats {
                let running = s.running.map_or_else(|| "its running helpers (memo unread)".to_owned(), |n| format!("its {n} running"));
                caps.push(SeatCap { seat: s.name.clone(), cap: Some(0), why: format!("burn-to-reset {login} {word}: {because}; no new agents, {running} finish") });
            }
            (word, format!("{because}: no new agents"))
        }
        (None, Some(prior)) => {
            let walled = prior.why == "week" || prior.peak_5h_pct >= k.wall_5h_pct;
            for s in seats {
                let back = prior.before.get(&s.name).copied().unwrap_or_else(|| target(s)).min(target(s));
                caps.push(SeatCap { seat: s.name.clone(), cap: Some(back), why: format!("burn-to-reset {login}: the {} hold ended; cap {back} restored", prior.why) });
                if walled {
                    wake.push(s.name.clone());
                }
            }
            (if h.pace_from.is_some() { "PACE" } else { "BURN" },
             format!("the {} hold ended: caps restored{}", prior.why, if walled { ", its seats woken" } else { "" }))
        }
        (None, None) => {
            let calm = calm_for_s.is_some_and(|c| c >= k.calm_s);
            let calm_said = match calm_for_s {
                Some(c) => format!("hub load5 under {} for {}", pct(k.calm_load5), crate::pools::span(c)),
                None => format!("hub load5 not under {} (or unread)", pct(k.calm_load5)),
            };
            for s in seats {
                let t = target(s);
                let (cap, said) = match s.cap {
                    Limit::Lanes(n) if n > t => (Some(t), format!("over its share {t}: lowered")),
                    Limit::Lanes(n) if n < t && calm => {
                        let up = (n + k.raise_step.max(1)).min(t);
                        (Some(up), format!("under its share {t}: raised {n} -> {up}, {calm_said}"))
                    }
                    Limit::Lanes(n) if n < t => (Some(n), format!("under its share {t}: held at {n} until the hub reads calm for {} ({calm_said})", crate::pools::span(k.calm_s))),
                    Limit::Lanes(n) => (Some(n), format!("at its share {n}")),
                    Limit::Uncapped => (Some(t), format!("uncapped: capped at its share {t}")),
                    Limit::Unknown => (None, "the door's cap did not read: left as it stands".to_owned()),
                };
                caps.push(SeatCap { seat: s.name.clone(), cap, why: format!("burn-to-reset {login}: {said}") });
            }
            (if h.pace_from.is_some() { "PACE" } else { "BURN" }, format!("{lanes} lanes over {} seats", seats.len()))
        }
    };
    let mut notice = None;
    if phase == "WEEK_FULL" && h.noticed_at.is_none() {
        let text = format!("{login} reads {}% of its week (natural reset in {}): its banked reset is yours to press. Until then \
                            burn-to-reset holds its seats at no new agents; after it, the new week is paced to land near 100% at \
                            the natural reset.", pct(r.week_pct), crate::pools::span(r.week_reset_h * 3600.0));
        h.noticed_at = Some(now);
        h.notice_owed = Some(text.clone());
        notice = Some(text);
    }
    let stamp = crate::clock::utc_stamp(now);
    for seat in &wake {
        if !h.wake_owed.iter().any(|w| &w.seat == seat) {
            h.wake_owed.push(Wake {
                seat: seat.clone(),
                key: format!("{PREMISE}{}-{seat}-{}", slug(login), now as i64),
                text: format!("burn-to-reset: {login}'s hold ended at {stamp} ({said}) and your helper cap is restored. If your \
                               last turn stopped at the usage wall, pick the work up where it stopped."),
            });
        }
    }
    Decision { phase, no_new_agents: h.hold.is_some(), caps, wake, notice, held: h, why: format!("{said}: {why}") }
}

/// The premise slug of a login: lowercase letters and digits, every other run one hyphen.
pub fn slug(login: &str) -> String {
    let mut out = String::new();
    for c in login.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').chars().take(128 - PREMISE.len()).collect()
}

/// One login word as it reads.
#[derive(Clone, Debug, PartialEq)]
pub struct LoginWord {
    pub login: String,
    pub lanes: u64,
    pub seats: Vec<(String, u64)>,
    pub valid_until: Option<String>,
}

/// `<login>=<lanes>:seats=<seat>[/<w>]+...[:valid_until=YYYY-MM-DD]`: Ok(None) once its day has ended, Err naming why a
/// word does not read (it then acts on nothing).
pub fn login_word(word: &str, clock: &Clock) -> Result<Option<LoginWord>, String> {
    let bad = |why: &str| Err(format!("{word:?}: {why}"));
    let Some((login, rest)) = word.split_once('=') else { return bad("no <login>=<lanes>") };
    let login = login.trim().to_lowercase();
    if login.is_empty() || login.chars().any(|c| c.is_whitespace() || c == ':') {
        return bad("no login");
    }
    let mut clauses = rest.split(':');
    let Some(lanes) = clauses.next().and_then(|n| n.parse::<u64>().ok()) else { return bad("its lanes are no whole number") };
    let (mut seats, mut valid_until) = (Vec::new(), None);
    for clause in clauses {
        match clause.split_once('=') {
            Some(("seats", list)) => {
                for item in list.split('+') {
                    let (name, w) = item.split_once('/').unwrap_or((item, "1"));
                    match w.parse::<u64>() {
                        Ok(w) if w >= 1 && crate::words::is_name(name) => seats.push((name.to_owned(), w)),
                        _ => return bad(&format!("seat {item:?} is no <seat>[/<weight >= 1>]")),
                    }
                }
            }
            Some(("valid_until", day)) => match clock.day_end(day) {
                Some(end) if end <= clock.now => return Ok(None),
                Some(_) => valid_until = Some(day.to_owned()),
                None => return bad(&format!("valid_until {day:?} is no YYYY-MM-DD day")),
            },
            _ => return bad(&format!("unknown clause {clause:?}")),
        }
    }
    if seats.is_empty() {
        return bad("it names no seats=");
    }
    Ok(Some(LoginWord { login, lanes, seats, valid_until }))
}

/// The state file: the hub's calm and each login's held passes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub hub_calm_since: Option<f64>,
    #[serde(default)]
    pub logins: BTreeMap<String, Held>,
}

fn load_state(path: &Path, max: u64) -> Result<State, String> {
    match fleetd_infra::fs::read_no_follow(path, max, false) {
        Ok((bytes, _)) => fleetd_infra::json::decode::<State>(&bytes).map_err(|e| format!("{} does not read ({e})", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(format!("{} did not read ({e})", path.display())),
    }
}

fn save_state(path: &Path, state: &State) -> Result<(), String> {
    let bytes = fleetd_infra::json::encode(state).map_err(|e| e.to_string())?;
    path.parent().map_or(Ok(()), fleetd_infra::fs::create_private_dirs).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{} was not replaced: {e}", path.display()))
}

/// load5 from a loadavg file (its second field).
fn load5(path: &Path) -> Result<f64, String> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, 4096, false).map_err(|e| format!("{} did not read ({e})", path.display()))?;
    String::from_utf8_lossy(&bytes)
        .split_whitespace()
        .nth(1)
        .and_then(|f| f.parse::<f64>().ok())
        .ok_or_else(|| format!("{} carries no load5", path.display()))
}

/// A seat's running helpers from its fresh free-slots memo (`stopguard.slots_memo_s`).
fn running(root: &Path, s: &Settings, seat: &str, now: f64) -> Option<u64> {
    let path = crate::seatlive::memo_path(&s.path(root, "planner.slots_dir"), seat);
    let max = s.number("planner.slots_memo_max_bytes").unwrap_or_default() as u64;
    // fail-open-allow: a seat whose memo does not read has no running count (None), which the hold's line says as "memo unread"; nothing is admitted or capped on it
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, max, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let fresh = doc["at"].as_f64().is_some_and(|at| (0.0..s.number("stopguard.slots_memo_s").unwrap_or_default()).contains(&(now - at)));
    fresh.then(|| doc["running"].as_u64()).flatten()
}

/// One login's reading from its native usage row (probe.rs `native_rows`), or why it does not read.
fn reading(row: Option<&Value>, k: &Knobs, now: f64) -> Result<Reading, String> {
    let row = row.ok_or("no native usage row names it")?;
    if row["state"] != "ok" {
        return Err(format!("its native usage row reads {}", row["state"].as_str().unwrap_or("?")));
    }
    let week_pct = row["longest_pct"].as_f64().ok_or("its row carries no 7d percent")?;
    let week_reset = row["week_reset"].as_f64().ok_or("its 7d window carries no reset")?;
    let (five, five_reset) = match (row["five_h_pct"].as_f64(), row["five_h_reset"].as_f64()) {
        (Some(p), Some(at)) => (p, at),
        // A full week decides without the 5h window; anything else waits for it (an unread meter is never room).
        _ if week_pct >= k.week_full_pct => (0.0, now),
        _ => return Err("its freshest row carries no 5h window".into()),
    };
    Ok(Reading { five_h_pct: five, five_h_reset_min: (five_reset - now) / 60.0, week_pct, week_reset_h: (week_reset - now) / 3600.0 })
}

/// The tell and the owner push the pass delivers through (bound on duty 5's clock; an on-demand probe has neither, and
/// whatever it owes waits in the state file for the next pass).
#[derive(Clone, Default)]
pub struct Doors {
    pub tell: Option<fleetd_bones::bnw::Tell>,
    pub push: Option<crate::Push>,
    /// The escalation lead: who a cap word's expiry notice goes to when no seat owns the word (capexpiry.rs).
    pub lead: Option<crate::agentcost::Lead>,
}

/// One cap word the probe writes for this mode: a count, or "default" to remove the word.
#[derive(Clone, Debug, PartialEq)]
pub struct Write {
    pub target: String,
    pub cap: Value,
    pub because: String,
    pub premise: Option<String>,
}

/// One pass of the mode inside the capacity probe: its record (logins, held, unknown, delivered, errors) and the cap words
/// to write. `native` reads the probe's native rows, asked only when a login word stands.
pub(crate) fn judge(verb: &Verb, dry: bool, inputs: &Inputs, s: &Settings, native: impl FnOnce() -> Result<Vec<Value>, String>,
                    doors: &Doors) -> (Value, Vec<Write>) {
    let mut rec = json!({"logins": [], "held": [], "unknown": [], "delivered": [], "owed": [], "errors": []});
    let push = |rec: &mut Value, k: &str, v: Value| {
        if let Some(list) = rec[k].as_array_mut() {
            list.push(v);
        }
    };
    let mut writes = Vec::new();
    let (now, root) = (verb.now, verb.state_root);
    let state_path = s.path(root, "capacity.burn_to_reset.state_file");
    let max = s.number("capacity.burn_to_reset.state_max_bytes").unwrap_or_default() as u64;
    let mut state = match load_state(&state_path, max) {
        Ok(st) => st,
        Err(why) => {
            push(&mut rec, "errors", json!(format!("burn-to-reset judged nothing: {why}")));
            return (rec, writes);
        }
    };
    let mut words = Vec::new();
    for w in s.words(LOGINS_KEY) {
        match login_word(&w, &inputs.clock) {
            Ok(Some(lw)) => words.push(lw),
            Ok(None) => {}
            Err(why) => push(&mut rec, "unknown", json!({"login": w, "detail": format!("malformed: {why}")})),
        }
    }
    let ours = |w: &crate::words::CapWord| w.premise.as_deref().is_some_and(|p| p.starts_with(PREMISE));
    let governed: Vec<&str> = words.iter().flat_map(|w| w.seats.iter().map(|(n, _)| n.as_str())).collect();
    // A word this mode wrote whose seat no standing login names any longer goes (a malformed word stands the sweep down,
    // as the probe's own sweep: a typo must not free a held seat).
    if rec["unknown"].as_array().is_some_and(Vec::is_empty) {
        for (seat, w) in &inputs.words {
            if !ours(w) || governed.contains(&seat.as_str()) {
                continue;
            }
            writes.push(Write { target: seat.clone(), cap: json!("default"), because: format!("burn-to-reset: no login word governs {seat} any longer (was {})", w.word), premise: None });
        }
    }
    state.logins.retain(|login, held| words.iter().any(|w| &w.login == login) || !held.wake_owed.is_empty() || held.notice_owed.is_some());
    if !words.is_empty() {
        let knobs = match Knobs::of(s) {
            Ok(k) => k,
            Err(why) => {
                push(&mut rec, "errors", json!(format!("burn-to-reset judged nothing: {why}")));
                return (rec, writes);
            }
        };
        let load_path = crate::meters::expand(&s.text("capacity.burn_to_reset.loadavg_file"));
        let calm_for = match load5(&load_path) {
            Ok(l) if l < knobs.calm_load5 => Some(now - *state.hub_calm_since.get_or_insert(now)),
            Ok(_) => {
                state.hub_calm_since = None;
                None
            }
            Err(why) => {
                state.hub_calm_since = None;
                push(&mut rec, "unknown", json!({"login": "hub", "detail": format!("hub load5 UNKNOWN, so no raise: {why}")}));
                None
            }
        };
        let rows = native();
        let premise_of = |login: &str| format!("{PREMISE}{}", slug(login));
        for lw in &words {
            let row = rows.as_ref().ok().and_then(|rows| rows.iter().find(|r| r["account"].as_str().is_some_and(|a| a.eq_ignore_ascii_case(&lw.login))));
            let r = match (&rows, reading(row, &knobs, now)) {
                (Err(why), _) => Err(why.clone()),
                (_, r) => r,
            };
            let r = match r {
                Ok(r) => r,
                Err(why) => {
                    push(&mut rec, "unknown", json!({"login": lw.login, "detail": format!("reading UNKNOWN, nothing moved: {why}")}));
                    continue;
                }
            };
            let seats: Vec<SeatNow> = lw.seats.iter().map(|(name, weight)| SeatNow {
                name: name.clone(),
                weight: *weight,
                running: running(root, s, name, now),
                cap: inputs.resolve(name).limit,
            }).collect();
            let held = state.logins.get(&lw.login).cloned().unwrap_or_default();
            let d = decide(now, &lw.login, &r, &seats, lw.lanes, &knobs, calm_for, &held);
            let premise = premise_of(&lw.login);
            let mut caps = Vec::new();
            for c in &d.caps {
                let standing = inputs.words.get(&c.seat).filter(|w| w.state != crate::words::State::Expired);
                if let Some(w) = standing.filter(|w| !ours(w)) {
                    push(&mut rec, "held", json!({"target": c.seat, "word": w.word, "detail": format!(
                        "a ruling not written by burn-to-reset stands ({}); {} left unapplied", w.premise.as_deref().unwrap_or("no premise"),
                        c.cap.map_or_else(|| "nothing".to_owned(), |n| format!("cap {n}")))}));
                    continue;
                }
                caps.push(json!({"seat": c.seat, "cap": c.cap, "why": c.why}));
                let Some(n) = c.cap else { continue };
                let same = standing.is_some_and(|w| w.cap == Some(n as i64) && w.premise.as_deref() == Some(premise.as_str()));
                if !same {
                    writes.push(Write { target: c.seat.clone(), cap: json!(n), because: c.why.clone(), premise: Some(premise.clone()) });
                }
            }
            push(&mut rec, "logins", json!({"login": lw.login, "phase": d.phase, "no_new_agents": d.no_new_agents, "why": d.why,
                                            "caps": caps, "wake": d.wake, "notice": d.notice}));
            state.logins.insert(lw.login.clone(), d.held);
        }
    }
    // What is owed goes out through the doors this call holds; the rest waits for the next pass.
    for (login, held) in state.logins.iter_mut() {
        let mut kept = Vec::new();
        for w in std::mem::take(&mut held.wake_owed) {
            match doors.tell.as_ref().filter(|_| !dry).map(|tell| tell(&w.seat, &w.text, &w.key)) {
                Some(Ok(())) => push(&mut rec, "delivered", json!(format!("wake {} ({login})", w.seat))),
                Some(Err(why)) => {
                    push(&mut rec, "errors", json!(format!("burn-to-reset: the wake row to {} did not go ({why}); kept owed", w.seat)));
                    kept.push(w);
                }
                None => {
                    push(&mut rec, "owed", json!(format!("wake {} ({login}): no tell on this call", w.seat)));
                    kept.push(w);
                }
            }
        }
        held.wake_owed = kept;
        if let Some(text) = held.notice_owed.take() {
            match doors.push.as_ref().filter(|_| !dry).map(|p| p(&text, "burn-to-reset", "capacity", "a banked reset is ready to press")) {
                Some(true) => push(&mut rec, "delivered", json!(format!("owner notice ({login})"))),
                Some(false) => {
                    push(&mut rec, "errors", json!(format!("burn-to-reset: the owner notice for {login} was not accepted; kept owed")));
                    held.notice_owed = Some(text);
                }
                None => {
                    push(&mut rec, "owed", json!(format!("owner notice ({login}): no push on this call")));
                    held.notice_owed = Some(text);
                }
            }
        }
    }
    if !dry && (!words.is_empty() || state_path.exists()) {
        if let Err(why) = save_state(&state_path, &state) {
            push(&mut rec, "errors", json!(format!("burn-to-reset: {why}")));
        }
    }
    (rec, writes)
}

/// The probe's lines for this mode's record.
pub(crate) fn lines(rec: &Value) -> Vec<String> {
    let list = |k: &str| rec[k].as_array().cloned().unwrap_or_default();
    let t = |v: &Value| crate::capverbs::plain(v);
    let mut out = Vec::new();
    for l in list("logins") {
        out.push(format!("  BURN_TO_RESET {} {}{}: {}", t(&l["login"]), t(&l["phase"]), if l["no_new_agents"] == true { " (no new agents)" } else { "" }, t(&l["why"])));
        for c in l["caps"].as_array().into_iter().flatten() {
            out.push(format!("    {} -> {} ({})", t(&c["seat"]), if c["cap"].is_null() { "unchanged".to_owned() } else { format!("cap {}", c["cap"]) }, t(&c["why"])));
        }
        if let Some(n) = l["notice"].as_str() {
            out.push(format!("    NOTICE {n}"));
        }
    }
    out.extend(list("held").iter().map(|h| format!("  BURN_TO_RESET HELD {}: {}", t(&h["target"]), t(&h["detail"]))));
    out.extend(list("unknown").iter().map(|u| format!("  BURN_TO_RESET UNKNOWN {}: {}", t(&u["login"]), t(&u["detail"]))));
    out.extend(list("delivered").iter().map(|d| format!("  BURN_TO_RESET sent {}", t(d))));
    out.extend(list("owed").iter().map(|d| format!("  BURN_TO_RESET owed {}", t(d))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_796_636_000.0; // 2026-12-07T09:33:20Z

    fn knobs() -> Knobs {
        let s = Settings::empty();
        Knobs::of(&s).unwrap_or_else(|why| panic!("{why}"))
    }

    fn seat(name: &str, cap: Limit, running: u64) -> SeatNow {
        SeatNow { name: name.into(), weight: 1, running: Some(running), cap }
    }

    fn caps(d: &Decision) -> Vec<(String, Option<u64>)> {
        d.caps.iter().map(|c| (c.seat.clone(), c.cap)).collect()
    }

    // The shipped defaults are the owner's numbers (1:27am PT: stop at 80; the hub rule: steps of 2 under load5 16 for 10 min).
    #[test]
    fn the_shipped_knobs_are_the_owners_numbers() {
        let k = knobs();
        assert_eq!((k.stop_5h_pct, k.wall_5h_pct, k.week_full_pct, k.raise_step, k.calm_load5, k.calm_s), (80.0, 100.0, 100.0, 2, 16.0, 600.0));
    }

    /// Tonight's readings (fleet creds, 12-07 ~09:30Z), as the table the lead ran by hand.
    #[test]
    fn tonights_readings_hold_the_hot_login_and_raise_the_cool_one() {
        let k = knobs();
        // The hot login: 5h 82% with 2.5 h left, week 60%: stop new agents on both its seats, let their helpers finish.
        let hot = Reading { five_h_pct: 82.0, five_h_reset_min: 150.0, week_pct: 60.0, week_reset_h: 73.0 };
        let seats = [seat("seat-a", Limit::Lanes(6), 3), seat("seat-b", Limit::Lanes(6), 1)];
        let d = decide(NOW, "hot@example.org", &hot, &seats, 12, &k, Some(3600.0), &Held::default());
        assert_eq!(d.phase, "WALL");
        assert!(d.no_new_agents);
        assert_eq!(caps(&d), vec![("seat-a".into(), Some(0)), ("seat-b".into(), Some(0))]);
        assert!(d.caps[0].why.contains("its 3 running finish"), "{:?}", d.caps[0]);
        assert_eq!((d.wake.clone(), d.notice.clone()), (vec![], None));
        let hold = d.held.hold.clone().unwrap_or_else(|| panic!("a hold"));
        assert_eq!((hold.why.as_str(), hold.before.get("seat-a").copied()), ("wall", Some(6)));
        // The cool login: 5h 4%, week 44%: its three seats split 12 lanes 4/4/4; a seat over its share is lowered at once, one under it
        // is raised by 2 because the hub read calm for an hour.
        let cool = Reading { five_h_pct: 4.0, five_h_reset_min: 260.0, week_pct: 44.0, week_reset_h: 64.0 };
        let seats = [seat("seat-c", Limit::Lanes(6), 2), seat("seat-d", Limit::Lanes(1), 0),
                     seat("seat-e", Limit::Uncapped, 0)];
        let d = decide(NOW, "cool@example.org", &cool, &seats, 12, &k, Some(3600.0), &Held::default());
        assert_eq!((d.phase, d.no_new_agents), ("BURN", false));
        assert_eq!(caps(&d), vec![("seat-c".into(), Some(4)), ("seat-d".into(), Some(3)), ("seat-e".into(), Some(4))]);
        // The same pass with the hub busy: the raise waits, the lowering does not.
        let d = decide(NOW, "cool@example.org", &cool, &seats, 12, &k, None, &Held::default());
        assert_eq!(caps(&d)[..2], [("seat-c".into(), Some(4)), ("seat-d".into(), Some(1))]);
        let d = decide(NOW, "cool@example.org", &cool, &seats, 12, &k, Some(300.0), &Held::default());
        assert_eq!(caps(&d)[1], ("seat-d".into(), Some(1)), "5 min calm is under calm_s 600");
    }

    #[test]
    fn the_window_reset_restores_the_caps_and_wakes_the_seats_the_wall_stopped() {
        let k = knobs();
        let seats = [seat("a", Limit::Lanes(0), 0), seat("b", Limit::Lanes(0), 0)];
        let walled = Reading { five_h_pct: 100.0, five_h_reset_min: 30.0, week_pct: 70.0, week_reset_h: 70.0 };
        let held = Held {
            hold: Some(Hold { why: "wall".into(), since: NOW - 3600.0, before: [("a".into(), 6), ("b".into(), 2)].into(), peak_5h_pct: 85.0 }),
            ..Held::default()
        };
        let d = decide(NOW, "hot@example.org", &walled, &seats, 12, &k, Some(3600.0), &held);
        assert_eq!((d.phase, caps(&d)[0].1), ("WALL", Some(0)));
        assert_eq!(d.held.hold.as_ref().map(|h| (h.peak_5h_pct, h.before.get("a").copied())), Some((100.0, Some(6))), "the peak rises, before stays");
        // The reset passed: the stale 100% reads empty, the caps come back as they stood (never above the share), and both
        // seats are owed a wake row because the window reached the wall.
        let after = Reading { five_h_reset_min: -2.0, ..walled };
        let d2 = decide(NOW + 1900.0, "hot@example.org", &after, &seats, 12, &k, None, &d.held);
        assert_eq!((d2.phase, d2.no_new_agents), ("BURN", false));
        assert_eq!(caps(&d2), vec![("a".into(), Some(6)), ("b".into(), Some(2))]);
        assert_eq!(d2.wake, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(d2.held.wake_owed.iter().map(|w| w.seat.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(d2.held.wake_owed[0].key.starts_with("burn-to-reset-hot-example-org-a-"), "{:?}", d2.held.wake_owed[0]);
        // A hold that never reached the wall restores without a wake.
        let mut soft = held.clone();
        if let Some(h) = soft.hold.as_mut() {
            h.peak_5h_pct = 85.0;
        }
        let d3 = decide(NOW, "hot@example.org", &Reading { five_h_pct: 10.0, five_h_reset_min: 290.0, ..walled }, &seats, 12, &k, None, &soft);
        assert_eq!((d3.wake.len(), caps(&d3)[0].1), (0, Some(6)));
    }

    #[test]
    fn a_full_week_notices_the_owner_once_and_his_reset_starts_the_pace() {
        let k = knobs();
        let seats = [seat("a", Limit::Lanes(6), 2)];
        let full = Reading { five_h_pct: 30.0, five_h_reset_min: 100.0, week_pct: 100.0, week_reset_h: 70.0 };
        let d = decide(NOW, "cool@example.org", &full, &seats, 6, &k, Some(3600.0), &Held::default());
        assert_eq!((d.phase, caps(&d)[0].1), ("WEEK_FULL", Some(0)));
        let notice = d.notice.clone().unwrap_or_else(|| panic!("the owner notice"));
        assert!(notice.starts_with("cool@example.org reads 100% of its week"), "{notice}");
        let again = decide(NOW + 300.0, "cool@example.org", &full, &seats, 6, &k, Some(3600.0), &d.held);
        assert_eq!(again.notice, None, "one notice per full week");
        // The owner pressed the reset: the week reads 0, the hold ends with a wake, and the pace runs to the natural reset.
        let pressed = Reading { week_pct: 0.0, week_reset_h: 69.0, ..full };
        let d2 = decide(NOW + 600.0, "cool@example.org", &pressed, &seats, 6, &k, Some(3600.0), &again.held);
        assert_eq!((d2.phase, caps(&d2)[0].1, d2.wake.clone()), ("PACE", Some(6), vec!["a".to_owned()]));
        assert_eq!(d2.held.pace_from, Some(NOW + 600.0));
        // 10 h into a 69 h pace the even line is 14.5%: 25% is ahead by more than the 5% slack, so new agents stop.
        let ahead = Reading { week_pct: 25.0, week_reset_h: 59.0, ..pressed };
        let d3 = decide(NOW + 600.0 + 36_000.0, "cool@example.org", &ahead, &seats, 6, &k, Some(3600.0), &d2.held);
        assert_eq!((d3.phase, caps(&d3)[0].1), ("PACE_HOLD", Some(0)));
        let behind = Reading { week_pct: 15.0, ..ahead };
        let d4 = decide(NOW + 600.0 + 36_000.0, "cool@example.org", &behind, &seats, 6, &k, Some(3600.0), &d3.held);
        assert_eq!((d4.phase, caps(&d4)[0].1, d4.wake.len()), ("PACE", Some(6), 0));
    }

    #[test]
    fn a_share_weight_splits_the_login_and_an_unread_cap_is_left() {
        let k = knobs();
        let r = Reading { five_h_pct: 10.0, five_h_reset_min: 200.0, week_pct: 50.0, week_reset_h: 50.0 };
        let mut a = seat("a", Limit::Lanes(12), 0);
        a.weight = 2;
        let seats = [a, seat("b", Limit::Lanes(12), 0), seat("c", Limit::Unknown, 0)];
        let d = decide(NOW, "x@example.org", &r, &seats, 12, &k, Some(3600.0), &Held::default());
        assert_eq!(caps(&d), vec![("a".into(), Some(6)), ("b".into(), Some(3)), ("c".into(), None)]);
    }

    #[test]
    fn a_login_word_reads_its_lanes_seats_weights_and_day() {
        let clock = Clock::utc(NOW);
        let w = login_word("Hot@Example.org=12:seats=seat-a/2+seat-b:valid_until=2026-12-10", &clock);
        assert_eq!(w, Ok(Some(LoginWord { login: "hot@example.org".into(), lanes: 12,
            seats: vec![("seat-a".into(), 2), ("seat-b".into(), 1)], valid_until: Some("2026-12-10".into()) })));
        assert_eq!(login_word("hot@example.org=12:seats=a:valid_until=2026-12-06", &clock), Ok(None), "an ended word is off");
        assert!(login_word("hot@example.org=12", &clock).is_err());
        assert!(login_word("hot@example.org=x:seats=a", &clock).is_err());
        assert!(login_word("hot@example.org=4:seats=a/0", &clock).is_err());
        assert_eq!(slug("hot@example.org"), "hot-example-org");
        assert!(crate::words::is_premise(&format!("{PREMISE}{}", slug("Cool@Example.org"))));
    }
}
