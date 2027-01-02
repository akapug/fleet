//! THE RULE. A seat that reads CRASHED (its program vanished while it was expected to be awake) or STUCK (a turn that is not
//! moving) is an incident, and so is a seat that has read Working with no live listener for `seatevents.deaf_turn_s` (its
//! turn ends with nothing armed to wake it; a hookless seat, woken only through its pane, owes no waiter and is never
//! deaf). Each is posted ONCE per incident, keyed on the seat and the instant this producer first saw its state (a stall
//! the pane-progress clock dated keeps that instant), so a re-poll of the same dead seat posts nothing and a seat that
//! comes back and dies again is a new incident. The row is addressed to the first live name in the seat's paging order
//! (duty 2's one walk, each name through its rest or rename stand-in, down to `seats.integrator_seat`), never to the dead
//! seat itself, and names the verb that brings it back.
//!
//! THE `alive.teammates` GATE lives in [`Owner::pass_once`], not only on the clock: a manual pass is the same wake to the
//! same teammate. An unreadable switch is off.

use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const SENDER: &str = "seat-events";
pub const REPORTED: [&str; 2] = [crate::state::CRASHED, crate::state::STUCK];
/// A seat reading Working with no live listener past `seatevents.deaf_turn_s`: its own kind, its clock this producer's.
pub const DEAF: &str = "deaf-turn";
pub const OWNER_PAGED: [&str; 2] = [crate::state::STUCK, DEAF];
pub const PUSH_KIND: &str = "seat-stall";
pub const STATE_NAME: &str = "seat-events.json";
const V: u64 = 1;
pub const KEEP_S: f64 = 7.0 * 86_400.0;
pub const RESUME_S: f64 = 3600.0;

/// One seat's state as the seat domain's one verdict reads it, with the facts this producer asks of it.
#[derive(Clone, Debug, Default)]
pub struct SeatRead {
    pub state: String,
    pub reason: String,
    /// The `saved` fact is exactly false (nothing saved to resume): the relaunch is a spawn, not a resume.
    pub saved_false: bool,
    /// The `listener` fact reads `none`.
    pub no_listener: bool,
    /// The `hookless` fact is exactly true (only its pane wakes it).
    pub hookless: bool,
    /// The relaunch that ends a turn that is not moving, as its family takes it ([`crate::relaunchstop::at_once`]).
    pub at_once: String,
    /// How many helpers of the seat run now (`None` = UNKNOWN): a row over one that has some or is unknown never advises ending it.
    pub helpers: Option<usize>,
}

/// What the producer reads and writes through: the seat domain, the authored lead, the room, the owner channel.
pub trait Seams {
    fn names(&self) -> Vec<String>;
    fn record(&self, seat: &str) -> Option<Map<String, Value>>;
    fn verdict(&self, seat: &str, now: f64) -> Result<SeatRead, String>;
    fn stalled_since(&self, seat: &str) -> Option<f64>;
    /// The seat has a standing archive record (one not ended).
    fn archived(&self, seat: &str) -> bool;
    fn leads(&self, seat: &str, record: &Map<String, Value>) -> Vec<String>;
    /// One row into `room`; Ok(true) when it was written.
    fn post(&self, room: &str, text: &str, key: &str) -> Result<bool, String>;
    /// One owner push of kind `seat-stall`; None when no owner channel is bound here.
    fn push(&self, body: &str, title: &str, reference: &str) -> Option<Result<bool, String>>;
    /// The ask behind `seat`'s down reading, in words, when a restart WAS ASKED FOR and its promise still stands. The
    /// front answers it through [`crate::relaunchqueue::promised`] and [`crate::relaunchqueue::phrase`], the one reader
    /// of the queue's record; `None` here is no ask, which is what makes a seat's own death a crash.
    fn restart_asked(&self, seat: &str) -> Option<String>;
    /// When a restart WAS ASKED FOR but never came back: its promise has elapsed (TAKEN_BACK set) and the seat is still
    /// down. The row then says "restart asked at ..., not back" instead of the plain CRASHED row. `None` when no restart
    /// was asked for, or when its promise still stands (then [`restart_asked`] answers it).
    fn restart_not_back(&self, seat: &str) -> Option<String>;
    fn helper_titles(&self, _seat: &str) -> Option<Vec<String>> {
        None
    }
    fn free(&self, _seat: &str) -> Result<bool, String> {
        Err("no pane host is bound on this front".into())
    }
    fn tell_go_on(&self, _seat: &str) -> Result<bool, String> {
        Err("no pane host is bound on this front".into())
    }
    fn resume(&self, _seat: &str) -> Result<bool, String> {
        Err("no resume door is bound on this front".into())
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub room: String,
    pub deaf_turn_s: f64,
    /// `alive.teammates`; None when it does not read (then off).
    pub teammates: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub seat: String,
    pub state: String,
    pub since: Value,
    pub relaunch: String,
    pub lead: Option<String>,
    pub kind: String,
    pub reason: String,
    pub helpers: Option<usize>,
    pub helper_titles: Vec<String>,
    /// The ask behind a Crashed seat, in the queue's own words: who asked for its restart and when (and what it waits
    /// on). `None` when no restart was asked for, so the seat went down on its own and the row says CRASHED.
    pub asked: Option<String>,
    /// When a restart was asked for but never came back: its promise elapsed (TAKEN_BACK set) and the seat is still
    /// down. `None` when no restart was asked for, or when its promise still stands (then [`asked`] answers it).
    pub not_back: Option<String>,
    /// The `saved` fact is exactly false (nothing saved to resume): the relaunch is a spawn, not a resume.
    pub saved_false: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub posted: Vec<String>,
    pub owed: Vec<String>,
    pub paged: Vec<String>,
    pub crashed: Vec<String>,
    pub stuck: Vec<String>,
    pub deaf: Vec<String>,
    pub disabled: Option<String>,
    pub freed: Vec<String>,
    pub resumed: Vec<String>,
}

pub fn state_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join(STATE_NAME)
}

fn epoch_ts(at: f64) -> String {
    if !at.is_finite() {
        return "?".into();
    }
    UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map_or_else(|| "?".into(), UtcTimestamp::format_utc_seconds)
}

fn spell(since: &Value) -> String {
    match since {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => {
            let x = n.as_f64().unwrap_or(0.0);
            if x.fract() == 0.0 && x.abs() < 1e16 { format!("{x:.1}") } else { format!("{x}") }
        }
        Value::Number(n) => n.to_string(),
        Value::Null => "unknown".into(),
        other => other.to_string(),
    }
}

pub fn incident_key(seat: &str, since: &Value, kind: &str) -> String {
    let key = format!("{seat}@{}", spell(since));
    if kind == crate::state::CRASHED { key } else { format!("{key}#{kind}") }
}

fn when(since: &Value) -> String {
    match since {
        Value::Number(n) => epoch_ts(n.as_f64().unwrap_or(0.0)),
        Value::String(s) if !s.is_empty() => s.clone(),
        _ => "an unrecorded time".into(),
    }
}

pub fn open_tool(reason: &str) -> Option<&str> {
    ["one foreground subagent", "one open tool call"].iter().find_map(|lead| reason.find(lead).map(|at| &reason[at..]))
}

use fleetd_bones::seat_passes::keep_up;

pub fn row_text(f: &Found, lead: &str) -> String {
    let seat = &f.seat;
    if f.kind == crate::state::STUCK {
        if let Some(arrest) = open_tool(&f.reason) {
            return format!("@{lead} SEAT ARRESTED: {seat} has had {arrest}");
        }
        let why = if f.reason.is_empty() { "its turn is jammed" } else { &f.reason };
        let cure = if f.helpers == Some(0) { format!("Restart it: {}", f.relaunch) } else { format!("So {}: read its pane (fleet seat where {seat})", keep_up(f.helpers)) };
        return format!("@{lead} SEAT STUCK: {seat} has been in a turn that is not moving since {} ({why}). {cure}", when(&f.since));
    }
    if f.kind == DEAF {
        let why = if f.reason.is_empty() { "no live waiter of this seat" } else { &f.reason };
        let then = if f.helpers == Some(0) { "then post to it or relaunch it".to_owned() } else { format!("then post to it and {}", keep_up(f.helpers)) };
        return format!("@{lead} SEAT DEAF IN ITS TURN: {seat} has read Working with no live listener since {}: rows outside its home room reach it late or not at all until it arms one ({why}). Fleet types the re-arm into a Claude Code seat's long turn itself; where this still stands, read its pane (fleet seat where {seat}), {then}", when(&f.since));
    }
    // A restart that was asked for is never told as a crash: the seat is down on a promise the queue already holds, so
    // the row names the ask and leaves the relaunch to it (a lead who relaunches by hand starts a second one).
    if let Some(asked) = &f.asked {
        return format!("@{lead} SEAT RESTART ASKED FOR: {seat} is down while a restart stands ({asked}); the queue brings it back, so relaunch it by hand only if that standing ends without it");
    }
    // A restart that never comes back IS told after the promise: its word was taken back and the seat is still down, so
    // the row names the ask and says it did not come back, instead of the plain CRASHED row.
    if let Some(not_back) = &f.not_back {
        return format!("@{lead} SEAT RESTART NOT BACK: {seat} is down on a restart asked for that never came back ({not_back}). Relaunch: {}", f.relaunch);
    }
    let helpers = if f.helper_titles.is_empty() {
        String::new()
    } else {
        let n = f.helper_titles.len();
        let mut titles = String::new();
        for (i, title) in f.helper_titles.iter().take(3).enumerate() {
            if i > 0 { titles.push_str(", "); }
            titles.push_str(title);
        }
        if n > 3 { titles.push_str(", ..."); }
        format!(" {n} helper(s) of it stand still: {titles}")
    };
    format!("[ACT] @{lead} SEAT CRASHED: {seat} is {} since {} (its program is gone while it was expected to be awake).{helpers} Relaunch: {}", f.state, when(&f.since), f.relaunch)
}

pub fn load(path: &Path) -> Map<String, Value> {
    let doc = fleetd_infra::fs::read_regular(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let mut doc = match doc {
        Some(Value::Object(m)) if m.get("v").and_then(Value::as_u64) == Some(V) && m.get("incidents").is_some_and(Value::is_object) => m,
        _ => {
            let mut m = Map::new();
            m.insert("v".into(), json!(V));
            m.insert("incidents".into(), json!({}));
            m
        }
    };
    for part in ["watching", "pushed", "down", "freed", "resumed"] {
        if !doc.get(part).is_some_and(Value::is_object) {
            doc.insert(part.into(), json!({}));
        }
    }
    doc
}

pub fn save(path: &Path, doc: &Map<String, Value>, now: f64) -> Result<(), String> {
    if !now.is_finite() {
        return Err("seat-events timestamp is not finite".into());
    }
    let num = |v: &Value| v.as_f64().filter(|_| !v.is_boolean());
    let fresh = |m: Option<&Value>, at: &dyn Fn(&Value) -> Option<f64>| -> Map<String, Value> {
        m.and_then(Value::as_object).into_iter().flatten().filter(|(_, v)| at(v).is_some_and(|t| now - t < KEEP_S)).map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let incidents = fresh(doc.get("incidents"), &|v| v.get("posted_at").and_then(num));
    let pushed = fresh(doc.get("pushed"), &|v| num(v));
    let resumed = fresh(doc.get("resumed"), &|v| num(v));
    let clocks = |part: &str| -> Map<String, Value> { doc.get(part).and_then(Value::as_object).into_iter().flatten().filter(|(_, v)| num(v).is_some()).map(|(k, v)| (k.clone(), v.clone())).collect() };
    let out = json!({"v": V, "incidents": incidents, "pushed": pushed, "freed": clocks("freed"), "watching": clocks("watching"), "down": clocks("down"), "resumed": resumed});
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
}

/// The producer over a global dir and its seams.
pub struct Owner<S: Seams> {
    pub global_dir: PathBuf,
    pub seams: S,
    pub passes: u64,
}

impl<S: Seams> Owner<S> {
    pub fn new(global_dir: &Path, seams: S) -> Self {
        Owner { global_dir: global_dir.to_path_buf(), seams, passes: 0 }
    }

    /// Every expected seat reading CRASHED or STUCK, and every seat that has read Working with no live listener for
    /// `deaf_turn_s` (its first sighting kept in `watching`, updated in place: a seat that stopped reading so is dropped).
    ///
    /// WHO IS TOLD. The first name in the seat's paging order ([`Seams::leads`]) that is neither the seat itself nor a
    /// seat reading Crashed in this same pass: a row addressed to the dead seat wakes nobody. None left: the incident
    /// is owed.
    pub fn scan(&self, now: f64, cfg: &Config, watching: &mut Map<String, Value>, down: &mut Map<String, Value>) -> Vec<Found> {
        if !now.is_finite() {
            return Vec::new();
        }
        let mut out: Vec<(Found, Map<String, Value>)> = Vec::new();
        let mut deaf_now = BTreeSet::new();
        let mut down_now = BTreeSet::new();
        let mut dead = BTreeSet::new();
        for seat in self.seams.names() {
            let Ok(v) = self.seams.verdict(&seat, now) else { continue };
            if v.state == crate::state::CRASHED {
                dead.insert(seat.to_lowercase());
            }
            let mut kind = v.state.clone();
            if v.state == crate::state::WORKING && cfg.deaf_turn_s.is_finite() && cfg.deaf_turn_s > 0.0 && v.no_listener && !v.hookless {
                deaf_now.insert(seat.clone());
                let first = watching.entry(seat.clone()).or_insert(json!(now)).as_f64().unwrap_or(now);
                if now - first < cfg.deaf_turn_s {
                    continue;
                }
                kind = DEAF.into();
            } else if !REPORTED.contains(&v.state.as_str()) {
                continue;
            }
            if self.seams.archived(&seat) {
                continue;
            }
            let since = if kind == DEAF {
                json!(epoch_ts(watching.get(&seat).and_then(Value::as_f64).unwrap_or(now)))
            } else {
                let episode = format!("{seat}#{kind}");
                down_now.insert(episode.clone());
                let first = down.entry(episode).or_insert(json!(now)).as_f64().unwrap_or(now);
                let dated = if kind == crate::state::STUCK { self.seams.stalled_since(&seat) } else { None };
                json!(epoch_ts(dated.unwrap_or(first)))
            };
            let record = self.seams.record(&seat).unwrap_or_default();
            let relaunch = if kind == crate::state::STUCK { v.at_once } else if v.saved_false { format!("fleet seat spawn {seat}") } else { format!("fleet seat resume {seat}") };
            // A restart that was asked for ends a seat on purpose: only a Crashed seat can be told that, never a stall.
            let asked = (kind == crate::state::CRASHED).then(|| self.seams.restart_asked(&seat)).flatten();
            let not_back = asked.is_none().then(|| self.seams.restart_not_back(&seat)).flatten();
            let helper_titles = (kind == crate::state::CRASHED).then(|| self.seams.helper_titles(&seat)).flatten().unwrap_or_default();
            out.push((Found { seat, state: v.state, since, relaunch, lead: None, kind, reason: v.reason, helpers: v.helpers, asked, not_back, helper_titles, saved_false: v.saved_false }, record));
        }
        watching.retain(|seat, _| deaf_now.contains(seat));
        down.retain(|episode, _| down_now.contains(episode));
        out.into_iter()
            .map(|(mut f, record)| {
                let me = f.seat.to_lowercase();
                f.lead = self.seams.leads(&f.seat, &record).into_iter().find(|l| {
                    let l = l.trim().to_lowercase();
                    !l.is_empty() && l != me && !dead.contains(&l)
                });
                f
            })
            .collect()
    }

    pub fn pass_once(&mut self, now: f64, cfg: &Config) -> Result<Report, String> {
        if !now.is_finite() {
            return Err("seat-events timestamp is not finite".into());
        }
        if cfg.teammates != Some(true) {
            return Ok(Report { disabled: Some("alive.teammates is off".into()), ..Report::default() });
        }
        let path = state_path(&self.global_dir);
        let mut doc = load(&path);
        let watched_before = doc.get("watching").cloned().unwrap_or_else(|| json!({}));
        let down_before = doc.get("down").cloned().unwrap_or_else(|| json!({}));
        let resumed_before = doc.get("resumed").cloned().unwrap_or_else(|| json!({}));
        let mut watching = doc.get("watching").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut down = doc.get("down").and_then(Value::as_object).cloned().unwrap_or_default();
        // The frees pressed, by incident key: a free is pressed once per incident, whether or not its row went in.
        let mut freed = doc.get("freed").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut resumed = doc.get("resumed").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut attempted = BTreeSet::new();
        let found = self.scan(now, cfg, &mut watching, &mut down);
        doc.insert("watching".into(), Value::Object(watching));
        doc.insert("down".into(), Value::Object(down));
        let mut report = Report::default();
        for f in &found {
            let key = incident_key(&f.seat, &f.since, &f.kind);
            let mut resumed_here = false;
            let mut resume_row: Option<String> = None;
            let told = doc.get("incidents").and_then(|i| i.get(&key)).is_some();
            if f.kind == crate::state::CRASHED && f.asked.is_none() && f.not_back.is_none() && !f.saved_false && f.lead.is_some() && !told {
                let within_hour = resumed.get(&f.seat).and_then(Value::as_f64).is_some_and(|at| now - at < RESUME_S);
                if !resumed.contains_key(&key) {
                    // This incident has not been resumed before: run the resume once.
                    if !within_hour && attempted.insert(format!("{}#resume", f.seat)) {
                        resumed.insert(f.seat.clone(), json!(now));
                        resumed.insert(key.clone(), json!(now));
                        match self.seams.resume(&f.seat) {
                            Ok(true) => {
                                resumed_here = true;
                                // The back stamp: this incident was brought back. A later pass that finds the seat
                                // still Crashed on it says so once ([`RESUME_DOWN`]), under its own key.
                                resumed.insert(format!("{key}#back"), json!(now));
                                report.resumed.push(f.seat.clone());
                            }
                            Ok(false) => resume_row = Some(format!("the resume ran but {} is not back", f.seat)),
                            Err(why) => resume_row = Some(format!("the resume did not run ({why})")),
                        }
                    } else if within_hour {
                        // Crashed again within the hour of a resume: the resume did not cure it, so today's row goes out
                        // with the words of the failure instead of running a second resume.
                        resume_row = Some("the seat crashed again within the hour of its last resume".into());
                    }
                }
            }
            let hung = f.kind == crate::state::STUCK && f.reason.contains(crate::gather::HUNG_REQUEST);
            let mut told = false;
            if hung && !freed.contains_key(&key) && attempted.insert(key.clone()) {
                let result = self.seams.free(&f.seat);
                if result.is_ok() {
                    freed.insert(key.clone(), json!(now));
                }
                report.freed.push(match result {
                    Ok(true) => {
                        told = match self.seams.tell_go_on(&f.seat) {
                            Ok(true) => true,
                            Ok(false) | Err(_) => false,
                        };
                        if told {
                            format!("{}: freed by the one Escape fleet pressed, told to go on", f.seat)
                        } else {
                            format!("{}: freed by the one Escape fleet pressed", f.seat)
                        }
                    }
                    Ok(false) => format!("{}: Escape attempted; turn end unconfirmed", f.seat),
                    Err(why) => format!("{}: nothing was freed ({why})", f.seat),
                });
            }
            // A hung turn that was freed is never told as stuck, to its lead or to its owner: the relaunch a stuck row
            // offers is the wrong next step, and an owner who pressed it would relaunch a pane that is alive again.
            let freed_row = format!("SEAT FREED: {}'s turn was freed by the one Escape fleet pressed, told to go on, and its work is open again", f.seat);
            let fyi_row = if resumed_here {
                Some(format!("@{} {}SEAT BACK: {} came back by itself; the resume fleet ran brought it up and its work is open again", f.lead.as_deref().unwrap_or("lead"), fleetd_infra::chat_lead::FYI_LEAD, f.seat))
            } else {
                None
            };
            let owner_row = if told { format!("@owner {freed_row}") } else if resumed_here { fyi_row.clone().unwrap_or_else(|| row_text(f, "owner")) } else { row_text(f, "owner") };
            let pushed = doc.get("pushed").and_then(|p| p.get(&key)).is_some();
            if OWNER_PAGED.contains(&f.kind.as_str()) && !pushed {
                let title = if told { "seat freed" } else if f.kind == crate::state::STUCK && open_tool(&f.reason).is_some() { "seat arrested" } else if f.kind == crate::state::STUCK { "seat stuck" } else { "seat deaf in its turn" };
                if let Some(Ok(true)) = self.seams.push(&owner_row, &format!("{title}: {}", f.seat), &key) {
                    if let Some(Value::Object(p)) = doc.get_mut("pushed") {
                        p.insert(key.clone(), json!(now));
                    }
                    report.paged.push(key.clone());
                }
            }
            if let Some(fyi) = &fyi_row {
                if matches!(self.seams.post(&cfg.room, fyi, &key), Ok(true)) {
                    if let Some(Value::Object(i)) = doc.get_mut("incidents") {
                        i.insert(key.clone(), json!({"seat": f.seat, "since": f.since, "posted_at": now}));
                    }
                    report.posted.push(key.clone());
                } else {
                    report.owed.push(key.clone());
                }
                continue;
            }
            let down = format!("{key}#down");
            let again = !resumed_here && resumed.contains_key(&format!("{key}#back")) && !resumed.contains_key(&down);
            if again {
                let lead = f.lead.as_deref().unwrap_or("lead");
                let act = row_text(f, lead);
                let (prefix, relaunch_tail) = act.rsplit_once("Relaunch: ").unwrap_or((act.as_str(), ""));
                let row = format!("{prefix} {} was resumed but is still down. Relaunch: {relaunch_tail}", f.seat);
                if matches!(self.seams.post(&cfg.room, &row, &down), Ok(true)) {
                    resumed.insert(down, json!(now));
                } else {
                    report.owed.push(down);
                    continue;
                }
            }
            if doc.get("incidents").and_then(|i| i.get(&key)).is_some() {
                continue;
            }
            let Some(lead) = f.lead.as_deref() else {
                report.owed.push(key);
                continue;
            };
            let row = if told {
                format!("@{lead} {freed_row}")
            } else if let Some(why) = resume_row {
                // The resume did not run, ran but left the seat down, or was not run within the hour: today's [ACT]
                // row with the words of the failure BEFORE the relaunch line, so the row still ends with the relaunch.
                let act = row_text(f, lead);
                let (prefix, relaunch_tail) = act.rsplit_once("Relaunch: ").unwrap_or((act.as_str(), ""));
                format!("{prefix} {why}. Relaunch: {relaunch_tail}")
            } else {
                row_text(f, lead)
            };
            if !matches!(self.seams.post(&cfg.room, &row, &key), Ok(true)) {
                report.owed.push(key);
                continue;
            }
            if let Some(Value::Object(i)) = doc.get_mut("incidents") {
                i.insert(key.clone(), json!({"seat": f.seat, "since": f.since, "posted_at": now}));
            }
            report.posted.push(key);
        }
        doc.insert("freed".into(), Value::Object(freed));
        doc.insert("resumed".into(), Value::Object(resumed));
        if !report.posted.is_empty() || !report.paged.is_empty() || !report.freed.is_empty() || !report.resumed.is_empty() || doc.get("watching") != Some(&watched_before) || doc.get("down") != Some(&down_before) || doc.get("resumed") != Some(&resumed_before) {
            save(&path, &doc, now)?;
        }
        self.passes += 1;
        for f in found {
            match f.kind.as_str() {
                crate::state::CRASHED if !report.resumed.contains(&f.seat) => report.crashed.push(f.seat),
                crate::state::STUCK => report.stuck.push(f.seat),
                _ => report.deaf.push(f.seat),
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    struct Fake {
        seats: BTreeMap<String, (SeatRead, Map<String, Value>)>,
        lead: Option<String>,
        /// The whole paging order, when a test names one (else just `lead`).
        order: RefCell<Option<Vec<String>>>,
        posts: RefCell<Vec<(String, String, String)>>,
        pushes: RefCell<Vec<String>>,
        /// The restarts asked for, seat -> the queue's words for the ask.
        asked: BTreeMap<String, String>,
        /// The restarts that never came back, seat -> the queue's words for the ask.
        not_back: BTreeMap<String, String>,
        titles: BTreeMap<String, Vec<String>>,
        freed: RefCell<Vec<String>>,
        /// The word the free answers; Err when no pane host is bound (the trait's own default).
        free: Result<bool, String>,
        go_on: RefCell<Vec<String>>,
        /// The word tell_go_on answers; Ok(true) is the line typed, Ok(false) the box not empty.
        told: Result<bool, String>,
        resumed: RefCell<Vec<String>>,
        /// The word resume answers; Ok(true) is the seat back, Ok(false) attempted but not back, Err(why) a refusal.
        resume: Result<bool, String>,
    }

    impl Default for Fake {
        fn default() -> Self { Self { seats: BTreeMap::new(), lead: None, order: RefCell::new(None), posts: RefCell::new(Vec::new()), pushes: RefCell::new(Vec::new()), asked: BTreeMap::new(), not_back: BTreeMap::new(), titles: BTreeMap::new(), freed: RefCell::new(Vec::new()), free: Ok(true), go_on: RefCell::new(Vec::new()), told: Ok(true), resumed: RefCell::new(Vec::new()), resume: Ok(true) } }
    }

    impl Seams for &Fake {
        fn names(&self) -> Vec<String> { self.seats.keys().cloned().collect() }
        fn record(&self, seat: &str) -> Option<Map<String, Value>> { self.seats.get(seat).map(|s| s.1.clone()) }
        fn verdict(&self, seat: &str, _now: f64) -> Result<SeatRead, String> { self.seats.get(seat).map(|s| s.0.clone()).ok_or_else(|| "no".into()) }
        fn stalled_since(&self, _seat: &str) -> Option<f64> { None }
        fn archived(&self, _seat: &str) -> bool { false }
        fn leads(&self, _seat: &str, _record: &Map<String, Value>) -> Vec<String> { self.order.borrow().clone().unwrap_or_else(|| self.lead.clone().into_iter().collect()) }
        fn post(&self, room: &str, text: &str, key: &str) -> Result<bool, String> { self.posts.borrow_mut().push((room.into(), text.into(), key.into())); Ok(true) }
        fn push(&self, body: &str, _title: &str, _r: &str) -> Option<Result<bool, String>> { self.pushes.borrow_mut().push(body.into()); Some(Ok(true)) }
        fn restart_asked(&self, seat: &str) -> Option<String> { self.asked.get(seat).cloned() }
        fn restart_not_back(&self, seat: &str) -> Option<String> { self.not_back.get(seat).cloned() }
        fn helper_titles(&self, seat: &str) -> Option<Vec<String>> { Some(self.titles.get(seat).cloned().unwrap_or_default()) }
        fn free(&self, seat: &str) -> Result<bool, String> { self.freed.borrow_mut().push(seat.into()); self.free.clone() }
        fn tell_go_on(&self, seat: &str) -> Result<bool, String> { self.go_on.borrow_mut().push(seat.into()); self.told.clone() }
        fn resume(&self, seat: &str) -> Result<bool, String> { self.resumed.borrow_mut().push(seat.into()); self.resume.clone() }
    }

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("seatevents-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_crash_is_posted_once_to_the_lead_and_an_unread_lead_leaves_it_owed() {
        let read = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p", "ts": "2026-12-05T10:00:00Z"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: None, resume: Ok(false), ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let g = dir();
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        // The episode is dated by the pass that first saw it (1000.0), never by the record's birth stamp.
        assert_eq!(r.owed, vec!["s1@1970-01-01T00:16:40Z"]);
        fake.lead = Some("boss".into());
        let r = Owner::new(&g, &fake).pass_once(1001.0, &cfg).unwrap();
        assert_eq!(r.posted, vec!["s1@1970-01-01T00:16:40Z"]);
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts[0].0, "seats");
        assert!(posts[0].1.starts_with("[ACT] @boss SEAT CRASHED: s1"), "{:?}", posts[0]);
        assert!(posts[0].1.contains("the resume ran but s1 is not back"), "{:?}", posts[0]);
        let r = Owner::new(&g, &fake).pass_once(1002.0, &cfg).unwrap();
        assert!(r.posted.is_empty() && r.crashed == vec!["s1"], "{r:?}");
        let off = Config { teammates: None, ..cfg };
        assert_eq!(Owner::new(&g, &fake).pass_once(1003.0, &off).unwrap().disabled.as_deref(), Some("alive.teammates is off"));
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_resumed_seat_that_is_still_down_gets_one_fyi_then_one_act() {
        let read = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let fake = Fake { lead: Some("boss".into()), resume: Ok(true), ..Fake::default() };
        let mut fake = Fake { seats: fake.seats, ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec));
        fake.lead = Some("boss".into());
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let g = dir();
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(r.resumed, vec!["s1".to_string()], "{r:?}");
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].1.contains("SEAT BACK: s1 came back by itself"), "{:?}", posts[0]);
        // The seat is still Crashed on two later passes: one [ACT], then silence.
        Owner::new(&g, &fake).pass_once(1001.0, &cfg).unwrap();
        Owner::new(&g, &fake).pass_once(1002.0, &cfg).unwrap();
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts[1].1.contains("s1 was resumed but is still down"), "{:?}", posts[1]);
        assert!(posts[1].2.ends_with("#down"), "{:?}", posts[1]);
        assert_eq!(*fake.resumed.borrow(), vec!["s1".to_string()], "{:?}", fake.resumed.borrow());
        let _ = std::fs::remove_dir_all(&g);
    }

    /// A restart that WAS ASKED FOR is never told as a crash. Relaunch: fleet seat resume <seat>" — a relaunch of one
    /// already queued. The ask reads through [`Seams::restart_asked`]; a seat with no ask still reads as the row above.
    #[test]
    fn a_seat_down_on_an_asked_restart_is_told_as_that_restart_and_never_as_a_crash() {
        let read = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec));
        fake.asked.insert("s1".into(), "queued at 2026-12-25T12:30:00Z by the operator: /exit typed into pane %1; it fires once its turn ends and its process is gone".into());
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let g = dir();
        Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        let row = fake.posts.borrow()[0].1.clone();
        assert!(row.starts_with("@boss SEAT RESTART ASKED FOR: s1 is down while a restart stands (queued at 2026-12-25T12:30:00Z by the operator"), "{row}");
        assert!(!row.contains("CRASHED") && !row.contains("its program is gone") && !row.contains("Relaunch:"), "{row}");
        // The ask changes the WORDING only: the episode still keys and dedupes as the crash it is, and the seat still
        // counts as down for the paging order (a row to a dead lead wakes nobody).
        let r = Owner::new(&g, &fake).pass_once(1001.0, &cfg).unwrap();
        assert!(r.posted.is_empty() && r.crashed == vec!["s1"], "{r:?}");
        let _ = std::fs::remove_dir_all(&g);
    }

    /// A restart that never comes back IS told after the promise: its word was taken back and the seat is still down, so
    /// the row names the ask and says it did not come back, instead of the plain CRASHED row. The ask reads through
    /// [`Seams::restart_not_back`]; a seat with no ask still reads as the CRASHED row.
    #[test]
    fn a_restart_that_never_comes_back_is_told_after_the_promise_with_not_back() {
        let read = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec));
        fake.not_back.insert("s1".into(), "queued at 2026-12-25T12:30:00Z by the operator: /exit typed into pane %1; it did not come in time, so the seat was told to go on working".into());
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let g = dir();
        Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        let row = fake.posts.borrow()[0].1.clone();
        assert!(row.starts_with("@boss SEAT RESTART NOT BACK: s1 is down on a restart asked for that never came back (queued at 2026-12-25T12:30:00Z by the operator"), "{row}");
        assert!(row.contains("Relaunch:"), "{row}");
        assert!(!row.contains("SEAT CRASHED") && !row.contains("its program is gone"), "{row}");
        let r = Owner::new(&g, &fake).pass_once(1001.0, &cfg).unwrap();
        assert!(r.posted.is_empty() && r.crashed == vec!["s1"], "{r:?}");
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_crash_row_opens_with_act_and_names_the_helpers_and_a_restart_in_progress_says_nothing() {
        let read = SeatRead { state: "Crashed".into(), helpers: Some(2), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), resume: Ok(false), ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec.clone()));
        fake.titles.insert("s1".into(), vec!["helper task/27815".into(), "helper task/24346".into()]);
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let g = dir();
        Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].1.starts_with("[ACT] @boss SEAT CRASHED: s1"), "{:?}", posts[0]);
        assert!(posts[0].1.contains("2 helper(s) of it stand still: helper task/27815, helper task/24346"), "{:?}", posts[0]);
        // The same episode on a second look within a minute: one row, once.
        let r = Owner::new(&g, &fake).pass_once(1030.0, &cfg).unwrap();
        assert!(r.posted.is_empty() && r.crashed == vec!["s1"], "{r:?}");
        assert_eq!(fake.posts.borrow().len(), 1, "the second look posts nothing");
        let _ = std::fs::remove_dir_all(&g);
        // A restart in progress is never told as a crash: the row is the ask, and names no helpers.
        let mut fake = Fake { lead: Some("boss".into()), ..Fake::default() };
        fake.seats.insert("s1".into(), (SeatRead { state: "Crashed".into(), helpers: Some(2), ..SeatRead::default() }, rec.clone()));
        fake.titles.insert("s1".into(), vec!["helper task/27815".into()]);
        fake.asked.insert("s1".into(), "queued at 2026-12-30T14:00:00Z by the operator".into());
        let g = dir();
        Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        let row = fake.posts.borrow()[0].1.clone();
        assert!(!row.contains("SEAT CRASHED") && !row.contains("stand still") && !row.contains("[ACT]"), "{row}");
        assert!(row.starts_with("@boss SEAT RESTART ASKED FOR: s1"), "{row}");
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_deaf_turn_is_reported_only_past_its_window_and_pages_the_owner_once() {
        let read = SeatRead { state: "Working".into(), no_listener: true, ..SeatRead::default() };
        let mut fake = Fake { lead: Some("boss".into()), ..Fake::default() };
        fake.seats.insert("s2".into(), (read, json!({"project": "p"}).as_object().cloned().unwrap()));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 100.0, teammates: Some(true) };
        let g = dir();
        assert!(Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap().deaf.is_empty());
        let r = Owner::new(&g, &fake).pass_once(1200.0, &cfg).unwrap();
        assert_eq!(r.deaf, vec!["s2"]);
        assert_eq!(r.paged.len(), 1);
        assert!(fake.posts.borrow()[0].1.starts_with("@boss SEAT DEAF IN ITS TURN: s2 has read Working with no live listener since 1970-01-01T00:16:40Z"), "{:?}", fake.posts.borrow());
        let r = Owner::new(&g, &fake).pass_once(1300.0, &cfg).unwrap();
        assert!(r.paged.is_empty() && r.posted.is_empty(), "{r:?}");
        assert_eq!(fake.pushes.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(&g);
    }

    /// One episode is one row; a recovery ends it.
    #[test]
    fn a_seat_that_comes_back_and_dies_again_is_a_new_incident() {
        let crashed = SeatRead { state: "Crashed".into(), ..SeatRead::default() };
        let rec = json!({"project": "p", "ts": "2026-10-07T02:44:39Z"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), ..Fake::default() };
        fake.seats.insert("s1".into(), (crashed.clone(), rec.clone()));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        assert_eq!(Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap().posted.len(), 1);
        assert!(Owner::new(&g, &fake).pass_once(1300.0, &cfg).unwrap().posted.is_empty(), "the same episode posts once");
        fake.seats.insert("s1".into(), (SeatRead { state: "Listening".into(), ..SeatRead::default() }, rec.clone()));
        Owner::new(&g, &fake).pass_once(1600.0, &cfg).unwrap();
        fake.seats.insert("s1".into(), (crashed, rec));
        let r = Owner::new(&g, &fake).pass_once(1900.0, &cfg).unwrap();
        assert_eq!(r.posted, vec!["s1@1970-01-01T00:31:40Z"], "a second crash is its own incident");
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts.len(), 3, "{posts:?}");
        assert!(posts[1].1.contains("s1 was resumed but is still down"), "{:?}", posts[1]);
        assert!(posts[1].2.ends_with("#down"), "{:?}", posts[1]);
        let _ = std::fs::remove_dir_all(&g);
    }

    /// The paging order is walked past the seat itself and past any seat this pass reads Crashed; a project with no
    /// lead falls through to the shared order's next name; nothing left is owed, never addressed to the dead.
    #[test]
    fn the_row_skips_the_dead_seat_and_a_dead_lead_and_is_owed_only_when_no_name_is_left() {
        let crashed = SeatRead { state: "Crashed".into(), ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let mut fake = Fake { resume: Ok(false), ..Fake::default() };
        fake.seats.insert("lead1".into(), (crashed.clone(), rec.clone()));
        fake.seats.insert("w".into(), (crashed, rec));
        *fake.order.borrow_mut() = Some(vec!["lead1".into(), "integrator".into()]);
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(r.posted.len(), 2, "{r:?}");
        assert!(fake.posts.borrow().iter().all(|p| p.1.starts_with("[ACT] @integrator SEAT CRASHED: ")), "{:?}", fake.posts.borrow());
        let _ = std::fs::remove_dir_all(&g);
        let g = dir();
        fake.seats.insert("lead1".into(), (SeatRead { state: "Listening".into(), ..SeatRead::default() }, Map::new()));
        *fake.order.borrow_mut() = Some(vec!["w".into()]);
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!((r.posted.len(), r.owed.len()), (0, 1), "only itself in its order: owed {r:?}");
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_stuck_seats_row_names_the_relaunch_its_family_takes() {
        let stuck = SeatRead { state: crate::state::STUCK.into(), at_once: "fleet seat relaunch w --no-drain".into(), helpers: Some(0), ..SeatRead::default() };
        let mut fake = Fake::default();
        fake.seats.insert("w".into(), (stuck, json!({"project": "p"}).as_object().cloned().unwrap()));
        *fake.order.borrow_mut() = Some(vec!["lead1".into()]);
        let g = dir();
        Owner::new(&g, &fake).pass_once(1000.0, &Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) }).unwrap();
        assert!(fake.posts.borrow().iter().any(|p| p.1.contains("SEAT STUCK") && p.1.ends_with("Restart it: fleet seat relaunch w --no-drain")), "{:?}", fake.posts.borrow());
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_hung_turn_is_freed_once_and_a_turn_held_by_a_tool_call_is_left_alone() {
        let g = dir();
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let hung = || SeatRead {
            state: crate::state::STUCK.into(), at_once: "fleet seat relaunch w --no-drain".into(), helpers: Some(0),
            reason: format!("its turn opened 28m ago and its transcript ends on a prompt: {}", crate::gather::HUNG_REQUEST),
            ..SeatRead::default()
        };
        let mut fake = Fake::default();
        fake.seats.insert("h".into(), (hung(), json!({"project": "p"}).as_object().cloned().unwrap()));
        *fake.order.borrow_mut() = Some(vec!["lead1".into()]);
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(&*fake.freed.borrow(), &["h".to_owned()], "the hung turn is freed by the one Escape: {r:?}");
        assert_eq!(&*fake.go_on.borrow(), &["h".to_owned()], "the seat is told to go on after the turn ended: {r:?}");
        assert!(fake.posts.borrow().iter().any(|p| p.1.contains("SEAT FREED") && p.1.contains("told to go on")), "{:?}", fake.posts.borrow());
        assert!(!fake.posts.borrow().iter().any(|p| p.1.contains("SEAT STUCK")), "a freed seat is not told as stuck: {:?}", fake.posts.borrow());
        // A second pass of the same incident tells nobody again and presses nothing again, on the state file's own
        // `freed` ledger (the one `save` writes), not on this pass's memory.
        Owner::new(&g, &fake).pass_once(1300.0, &cfg).unwrap();
        assert_eq!(fake.freed.borrow().len(), 1, "freed ONCE, never a second: {:?}", fake.freed.borrow());
        assert_eq!(fake.go_on.borrow().len(), 1, "told ONCE, never a second: {:?}", fake.go_on.borrow());
        let kept = std::fs::read_to_string(state_path(&g)).unwrap();
        assert!(kept.contains("\"freed\""), "the free is on the state file, so a restart or an owed row cannot press twice: {kept}");
        // THE CONTROL ONE: a turn held by one open tool call is arrested, and fleet frees nothing and tells it nothing.
        let mut fake2 = Fake::default();
        fake2.seats.insert("t".into(), (
            SeatRead { state: crate::state::STUCK.into(), helpers: Some(0), reason: "its turn is held by one open tool call: shell".into(), ..SeatRead::default() },
            json!({"project": "p"}).as_object().cloned().unwrap(),
        ));
        *fake2.order.borrow_mut() = Some(vec!["lead1".into()]);
        Owner::new(&g, &fake2).pass_once(1000.0, &cfg).unwrap();
        assert!(fake2.freed.borrow().is_empty(), "a long tool call is left alone: {:?}", fake2.freed.borrow());
        assert!(fake2.go_on.borrow().is_empty(), "a turn left alone is told nothing: {:?}", fake2.go_on.borrow());
        // THE CONTROL TWO: a turn whose Escape did NOT end it is freed but not told, because its turn is still open.
        let mut fake3 = Fake::default();
        fake3.seats.insert("n".into(), (hung(), json!({"project": "p"}).as_object().cloned().unwrap()));
        fake3.free = Ok(false);
        *fake3.order.borrow_mut() = Some(vec!["lead1".into()]);
        Owner::new(&g, &fake3).pass_once(1000.0, &cfg).unwrap();
        Owner::new(&g, &fake3).pass_once(1300.0, &cfg).unwrap();
        assert_eq!(&*fake3.freed.borrow(), &["n".to_owned()], "the Escape is still pressed: {:?}", fake3.freed.borrow());
        assert!(fake3.go_on.borrow().is_empty(), "a turn that did not end is told nothing: {:?}", fake3.go_on.borrow());
        assert!(fake3.posts.borrow().iter().any(|p| p.1.contains("SEAT STUCK")), "a turn that did not end is still told as stuck: {:?}", fake3.posts.borrow());
        // A lookup refusal sent nothing. Reload the same incident after its rows went out.
        let mut retry = Fake { lead: Some("lead1".into()), free: Err("pane list unavailable".into()), ..Fake::default() };
        retry.seats.insert("r".into(), (hung(), Map::new()));
        Owner::new(&g, &retry).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(retry.freed.borrow().len(), 1, "no retry within the pass");
        assert!(retry.go_on.borrow().is_empty());
        retry.free = Ok(true);
        Owner::new(&g, &retry).pass_once(1300.0, &cfg).unwrap();
        assert_eq!(retry.freed.borrow().len(), 2, "a lookup refusal must not spend the Escape");
        Owner::new(&g, &retry).pass_once(1600.0, &cfg).unwrap();
        assert_eq!(retry.freed.borrow().len(), 2, "the later press spent the Escape");
        assert_eq!(&*retry.go_on.borrow(), &["r"]);
        assert_eq!(retry.posts.borrow().len(), 1);
        assert_eq!(retry.pushes.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(&g);
    }

    // danger: refusal: a restart advised over running helpers cuts their work.
    #[test]
    fn no_row_advises_a_restart_while_helpers_of_the_seat_run() {
        for kind in [crate::state::STUCK, DEAF] {
            let f = Found { seat: "w".into(), state: "Working".into(), since: json!(null), relaunch: "fleet seat relaunch w --no-drain".into(), lead: None, kind: kind.into(), reason: String::new(), helpers: Some(2), asked: None, not_back: None, helper_titles: Vec::new(), saved_false: false };
            let row = row_text(&f, "L");
            assert!(!row.contains("relaunch") && row.contains("2 helper(s) of it run") && row.contains("fleet seat where w"), "{row}");
            let unknown = Found { helpers: None, ..f };
            let row_u = row_text(&unknown, "L");
            assert!(!row_u.contains("relaunch") && !row_u.contains("Restart it") && row_u.contains("unknown") && row_u.contains("fleet seat where w"), "{row_u}");
        }
    }

    #[test]
    fn an_arrested_turn_names_the_one_thing_holding_it() {
        let f = Found { seat: "d".into(), state: "Stuck".into(), since: json!(null), relaunch: String::new(), lead: None, kind: "Stuck".into(), reason: "Devin's turn is held by one open tool call: shell".into(), helpers: Some(0), asked: None, not_back: None, helper_titles: Vec::new(), saved_false: false };
        assert_eq!(row_text(&f, "L"), "@L SEAT ARRESTED: d has had one open tool call: shell");
        assert_eq!(incident_key("d", &json!(5.0), "Stuck"), "d@5.0#Stuck");
    }

    #[test]
    fn a_crashed_seat_is_resumed_once_and_told_as_back_by_itself() {
        let read = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), resume: Ok(true), ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(r.resumed, vec!["s1"], "{r:?}");
        assert!(r.crashed.is_empty(), "a resumed seat is not crashed: {r:?}");
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].1.starts_with("@boss FYI, nothing to do: SEAT BACK: s1 came back by itself"), "{:?}", posts[0]);
        assert!(!posts[0].1.contains("[ACT]"), "the resume ran, so no [ACT] row: {:?}", posts[0]);
        // A second look within the hour posts nothing: the resume ran once, the incident is spent.
        let r = Owner::new(&g, &fake).pass_once(1300.0, &cfg).unwrap();
        assert!(r.posted.is_empty(), "the same episode posts once: {r:?}");
        assert_eq!(fake.resumed.borrow().len(), 1, "the resume ran once: {:?}", fake.resumed.borrow());
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_resume_that_did_not_run_posts_the_act_row_with_the_failure_words() {
        let read = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), resume: Err("the register did not read".into()), ..Fake::default() };
        fake.seats.insert("s1".into(), (read, rec));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert!(r.resumed.is_empty(), "a resume that did not run is not a seat back: {r:?}");
        assert_eq!(r.crashed, vec!["s1"], "{r:?}");
        let posts = fake.posts.borrow().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].1.starts_with("[ACT] @boss SEAT CRASHED: s1"), "{:?}", posts[0]);
        assert!(posts[0].1.contains("the resume did not run (the register did not read)"), "{:?}", posts[0]);
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_seat_that_crashes_again_within_the_hour_is_not_resumed_a_second_time() {
        let crashed = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p", "ts": "2026-12-30T10:00:00Z"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), resume: Ok(true), ..Fake::default() };
        fake.seats.insert("s1".into(), (crashed.clone(), rec.clone()));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        // First crash: resumed, FYI row.
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(r.resumed, vec!["s1"], "{r:?}");
        // The seat comes back, then dies again within the hour of the first resume (1000 + 1800 = 2800 < 3600).
        fake.seats.insert("s1".into(), (SeatRead { state: "Listening".into(), ..SeatRead::default() }, rec.clone()));
        Owner::new(&g, &fake).pass_once(1600.0, &cfg).unwrap();
        fake.seats.insert("s1".into(), (crashed, rec));
        let r = Owner::new(&g, &fake).pass_once(2200.0, &cfg).unwrap();
        assert!(r.resumed.is_empty(), "a seat crashed within the hour is not resumed again: {r:?}");
        assert_eq!(fake.resumed.borrow().len(), 1, "the resume ran once, not twice: {:?}", fake.resumed.borrow());
        let posts = fake.posts.borrow().clone();
        // Two rows: the first FYI, then the [ACT] row with the hour-gate words.
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts[1].1.contains("the seat crashed again within the hour of its last resume"), "{:?}", posts[1]);
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn a_seat_that_crashes_again_past_the_hour_is_resumed_a_second_time() {
        let crashed = SeatRead { state: "Crashed".into(), saved_false: false, ..SeatRead::default() };
        let rec = json!({"project": "p", "ts": "2026-12-30T10:00:00Z"}).as_object().cloned().unwrap();
        let mut fake = Fake { lead: Some("boss".into()), resume: Ok(true), ..Fake::default() };
        fake.seats.insert("s1".into(), (crashed.clone(), rec.clone()));
        let cfg = Config { room: "seats".into(), deaf_turn_s: 0.0, teammates: Some(true) };
        let g = dir();
        // First crash at 1000: resumed.
        let r = Owner::new(&g, &fake).pass_once(1000.0, &cfg).unwrap();
        assert_eq!(r.resumed, vec!["s1"], "{r:?}");
        // The seat comes back, then dies again PAST the hour (1000 + 3601 = 4601).
        fake.seats.insert("s1".into(), (SeatRead { state: "Listening".into(), ..SeatRead::default() }, rec.clone()));
        Owner::new(&g, &fake).pass_once(1600.0, &cfg).unwrap();
        fake.seats.insert("s1".into(), (crashed, rec));
        let r = Owner::new(&g, &fake).pass_once(4601.0, &cfg).unwrap();
        assert_eq!(r.resumed, vec!["s1"], "a seat crashed past the hour is resumed again: {r:?}");
        assert_eq!(fake.resumed.borrow().len(), 2, "the resume ran twice: {:?}", fake.resumed.borrow());
        let _ = std::fs::remove_dir_all(&g);
    }

}
#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    struct DeafFake;
    impl Seams for DeafFake {
        fn names(&self) -> Vec<String> { vec!["s1".into()] }
        fn record(&self, _seat: &str) -> Option<Map<String, Value>> { Some(Map::new()) }
        fn verdict(&self, _seat: &str, _now: f64) -> Result<SeatRead, String> {
            Ok(SeatRead { state: crate::state::WORKING.into(), no_listener: true, ..SeatRead::default() })
        }
        fn stalled_since(&self, _seat: &str) -> Option<f64> { None }
        fn archived(&self, _seat: &str) -> bool { false }
        fn leads(&self, _seat: &str, _record: &Map<String, Value>) -> Vec<String> { vec!["lead".into()] }
        fn post(&self, _room: &str, _text: &str, _key: &str) -> Result<bool, String> { Ok(true) }
        fn push(&self, _body: &str, _title: &str, _reference: &str) -> Option<Result<bool, String>> { None }
        fn restart_asked(&self, _seat: &str) -> Option<String> { None }
        fn restart_not_back(&self, _seat: &str) -> Option<String> { None }
    }

    #[test]
    fn non_finite_timestamps_do_not_wipe_ledger_or_fire_deaf() {
        assert_eq!(epoch_ts(f64::NAN), "?");
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-seatevents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = state_path(&dir);
        let mut doc = load(&path);
        doc.insert("incidents".into(), json!({"s1@1000": {"seat": "s1", "since": 1000.0, "posted_at": 1000.0}}));
        save(&path, &doc, 1000.0).unwrap();
        assert!(save(&path, &doc, f64::NAN).is_err());
        let reloaded = load(&path);
        assert!(reloaded["incidents"].get("s1@1000").is_some(), "NaN save must not wipe existing incidents");
        let cfg = Config { room: "seats".into(), deaf_turn_s: 1800.0, teammates: Some(true) };
        let mut watching = Map::new();
        let mut down = Map::new();
        let found = Owner::new(&dir, DeafFake).scan(f64::NAN, &cfg, &mut watching, &mut down);
        assert!(found.is_empty(), "NaN clock must not fire deaf-turn incident");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
