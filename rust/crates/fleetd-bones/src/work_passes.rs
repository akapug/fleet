
use crate::kernel::clock_hm;
use fleetd_infra::json::decode;
use fleetd_infra::time::{age_m_hm, state_age, UtcTimestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

// Shared time / formatting helpers
pub fn clock_day_hm(at: Option<f64>) -> String {
    match at {
        Some(t) if t >= 0.0 => UtcTimestamp::from_unix_parts(t as i64, 0).map_or_else(
            || "?".into(),
            |ts| { let s = ts.format_utc_seconds(); format!("{} {}Z", &s[5..10], &s[11..16]) },
        ),
        _ => "?".into(),
    }
}

pub fn format_span(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 60 { format!("{s}s") }
    else if s < 3600 { format!("{}m", s / 60) }
    else if s < 86400 { format!("{}h{:02}m", s / 3600, (s % 3600) / 60) }
    else { format!("{}d{:02}h", s / 86400, (s % 86400) / 3600) }
}

pub(crate) fn flag_str<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.get(args.iter().position(|a| a == name)? + 1).map(String::as_str)
}

pub(crate) fn clip_str(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars { collapsed }
    else if max_chars > 3 {
        let mut s: String = collapsed.chars().take(max_chars - 3).collect();
        while s.ends_with(' ') { s.pop(); }
        s.push_str("...");
        s
    } else { collapsed.chars().take(max_chars).collect() }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FollowRecord {
    pub id: String, pub kind: Option<String>, pub owner: Option<String>, pub state: Option<String>,
    pub due: Option<f64>, pub recheck_s: Option<f64>, pub title: Option<String>, pub next: Option<String>,
    pub priority: Option<Value>, pub refs: Option<Value>, pub closed: Option<Value>, pub ev: Option<Value>,
    pub by: Option<String>, pub placed: Option<Value>, pub about: Option<Value>, pub at: f64,
}

pub fn decode_follow(line: &str, now: f64) -> Option<FollowRecord> {
    let row: Value = decode(line.as_bytes()).ok()?;
    let obj = row.as_object()?;
    let id = obj.get("id")?.as_str()?.to_string();
    let str_f = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
    let val_f = |k: &str| obj.get(k).cloned();
    Some(FollowRecord {
        id, kind: str_f("kind"), owner: str_f("owner"), state: str_f("state"),
        due: obj.get("due").and_then(Value::as_f64), recheck_s: obj.get("recheck_s").and_then(Value::as_f64),
        title: str_f("title"), next: str_f("next"), priority: val_f("priority"), refs: val_f("refs"),
        closed: val_f("closed"), ev: val_f("ev"), by: str_f("by"), placed: val_f("placed"),
        about: val_f("about"), at: obj.get("at").and_then(Value::as_f64).unwrap_or(now),
    })
}

#[derive(Clone, Debug)]
pub struct OutboundConfig {
    pub enabled: bool, pub due_min: f64, pub min_window_min: f64,
    pub reminders: u32, pub horizon_hours: f64, pub refused_min: u64,
}

#[derive(Clone, Debug)]
pub struct OutboundAsk {
    pub id: String, pub from: String, pub to: Vec<String>, pub room: String, pub dm: bool,
    pub head: String, pub due: Option<f64>, pub at: f64, pub answered: BTreeMap<String, String>,
}

/// The api window the send state's wording names (seat-health's `SEATHEALTH_API_WINDOW_S`, 30 m):
/// an unwatched route's hook call reads "works:" only while younger than it.
const API_WINDOW_S: f64 = 1800.0;

#[derive(Clone, Debug)]
pub struct RefusedRun {
    pub since: f64, pub last: f64, pub failed: u64, pub held: u64,
    pub gates: Vec<String>, pub cause: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SendMemory {
    pub read_at: Option<f64>, pub rested: Option<String>, pub reading: Option<String>,
    pub last_ok: Option<f64>, pub refused: Option<RefusedRun>,
    pub route_watched: Option<bool>, pub hook_call_at: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct IdleReading { pub at: f64, pub listening: Option<bool>, pub held: Option<u64> }

#[derive(Clone, Debug)]
pub struct PaneReading { pub at: f64, pub firing: bool, pub reading: Option<String> }

#[derive(Clone, Debug, Default)]
pub struct OutboundState {
    pub asks: BTreeMap<String, OutboundAsk>, pub send: BTreeMap<String, SendMemory>,
    pub pane: BTreeMap<String, PaneReading>, pub idle: BTreeMap<String, IdleReading>,
    pub width: BTreeMap<String, (f64, Option<String>)>,
}

#[derive(Clone, Debug, Default)]
pub struct SendSample {
    pub at: f64, pub last_ok: Option<f64>, pub count: u64, pub held: u64,
    pub trying_last: Option<f64>, pub since: Option<f64>, pub gates: Vec<String>,
    pub cause: Option<String>, pub rested: Option<String>, pub reading: Option<String>,
    pub route_watched: Option<bool>, pub hook_call_at: Option<f64>,
}

pub fn outbound_remember_send(state: &mut OutboundState, seat: &str, sample: SendSample) {
    let rec = state.send.entry(seat.to_lowercase()).or_default();
    rec.read_at = Some(sample.at);
    rec.rested = sample.rested;
    rec.reading = sample.reading;
    rec.route_watched = sample.route_watched;
    rec.hook_call_at = sample.hook_call_at;
    if let Some(ok) = sample.last_ok { rec.last_ok = Some(rec.last_ok.map_or(ok, |p| p.max(ok))); }
    if let (Some(ref_run), Some(ok)) = (&rec.refused, rec.last_ok) {
        if ok > ref_run.last { rec.refused = None; }
    }
    let Some(last) = sample.trying_last else { return };
    if (sample.count == 0 && sample.held == 0) || rec.last_ok.is_some_and(|ok| ok >= last) { return; }
    let since_val = sample.since.unwrap_or(last);
    let mut gate_set: BTreeSet<String> = rec.refused.as_ref().map(|r| r.gates.iter().cloned().collect()).unwrap_or_default();
    gate_set.extend(sample.gates);
    let merged_gates: Vec<String> = gate_set.into_iter().collect();
    match &mut rec.refused {
        None => rec.refused = Some(RefusedRun { since: since_val, last, failed: sample.count, held: sample.held, gates: merged_gates, cause: sample.cause }),
        Some(r) => {
            r.since = r.since.min(since_val); r.last = r.last.max(last);
            r.failed = r.failed.max(sample.count); r.held = r.held.max(sample.held);
            r.gates = merged_gates;
            if sample.cause.is_some() { r.cause = sample.cause; }
        }
    }
}

pub fn outbound_send_state(state: &OutboundState, seat: &str, now: f64, refused_min: u64) -> (Option<&'static str>, String) {
    let Some(rec) = state.send.get(&seat.to_lowercase()) else {
        return (None, "send state UNKNOWN (seat-health has read no request of it since this resident started)".into());
    };
    if let Some(ref_run) = &rec.refused {
        let total = ref_run.held + ref_run.failed;
        if total < refused_min {
            return (None, format!("{total} request(s) refused at {} and none through since ({} ago); the seat may just be idle", clock_hm(Some(ref_run.last)), age_m_hm(now - ref_run.last)));
        }
        let mut parts = Vec::new();
        if ref_run.held > 0 {
            let g = if ref_run.gates.is_empty() { String::new() } else { format!(" ({})", ref_run.gates.join(", ")) };
            parts.push(format!("{} refused by fleet's proxy gate{g}", ref_run.held));
        }
        if ref_run.failed > 0 && ref_run.cause.as_deref().is_some_and(|c| c.contains(" request over its cap #")) {
            parts.push(format!("{} refused by fleet's proxy gate (request over its cap)", ref_run.failed));
        } else if ref_run.failed > 0 {
            let c = ref_run.cause.as_deref().map_or(String::new(), |s| format!(" ({s})"));
            parts.push(format!("{} failed upstream{c}", ref_run.failed));
        }
        let span = if (ref_run.since as i64) / 60 == (ref_run.last as i64) / 60 {
            clock_hm(Some(ref_run.since))
        } else {
            format!("{}-{}", clock_hm(Some(ref_run.since)), clock_hm(Some(ref_run.last)))
        };
        return (Some("cannot"), format!(
            "CANNOT SEND: its requests at {span} were refused, {}, and none has gone through since ({} ago), so it will not answer until that is fixed",
            parts.join(" and "), age_m_hm(now - ref_run.last)
        ));
    }
    if let Some(rested) = &rec.rested {
        return (Some("held"), format!("HELD on purpose, so it will not answer until released ({rested})"));
    }
    if let Some(ok) = rec.last_ok {
        return (None, format!("its requests go through (last {})", clock_hm(Some(ok))));
    }
    if rec.route_watched == Some(true) {
        return (None, format!("no request of it in the 30m api window (read {})", clock_hm(rec.read_at)));
    }
    match rec.hook_call_at {
        Some(call) if now - call < API_WINDOW_S => {
            (None, format!("works: its own hooks saw a call {} ago", state_age(now - call)))
        }
        Some(call) => (None, format!("its own hooks last saw a call {} ago", state_age(now - call))),
        None => (None, "not read: no route of it is watched".to_owned()),
    }
}

pub fn outbound_schedule(rec: &OutboundAsk, cfg: &OutboundConfig) -> (f64, f64) {
    let first = rec.due.unwrap_or(rec.at + cfg.due_min * 60.0);
    (first, (first - rec.at).max(cfg.min_window_min * 60.0))
}

pub type DueItem = (String, String, u32, f64);

pub fn outbound_due_now(state: &OutboundState, now: f64, cfg: &OutboundConfig) -> (Vec<DueItem>, Option<f64>) {
    if !cfg.enabled || cfg.reminders == 0 { return (Vec::new(), None); }
    let (horizon, mut out, mut wake) = (cfg.horizon_hours * 3600.0, Vec::new(), None::<f64>);
    for rec in state.asks.values().filter(|r| (now - r.at) <= horizon) {
        let silent: Vec<&String> = rec.to.iter().filter(|t| !rec.answered.contains_key(*t)).collect();
        if silent.is_empty() { continue; }
        let (first, window) = outbound_schedule(rec, cfg);
        if now < first { wake = Some(wake.map_or(first, |w| w.min(first))); continue; }
        let n = (((now - first) / window).floor() as u32).min(cfg.reminders - 1);
        if n + 1 < cfg.reminders {
            let nxt = first + ((n + 1) as f64) * window;
            wake = Some(wake.map_or(nxt, |w| w.min(nxt)));
        }
        let due_at = first + (n as f64) * window;
        for t in silent { out.push((rec.id.clone(), t.clone(), n, due_at)); }
    }
    (out, wake)
}

pub fn outbound_dm_text(rec: &OutboundAsk, target: &str, word: &str, age: &str, live: &str, n: u32) -> String {
    let head = rec.head.chars().take(140).collect::<String>().replace('@', "").replace("[ACT]", "ACT");
    let place = if rec.dm { "dm".to_string() } else { format!("#{}", rec.room) };
    let rem = if n == 0 { String::new() } else { format!(", reminder {n}") };
    format!(
        "[fleet outbound] @{}: {target} has not answered your ask {} in {place}, {age} ago ({word}){rem}: \"{head}\". Its state: {live}. Re-route it, fix the seat, or withdraw it: `fleet chat pending --withdraw {}`.",
        rec.from, rec.id, rec.id
    )
}

pub mod checks;
pub use checks::*;
