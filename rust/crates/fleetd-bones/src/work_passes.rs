//! Gen5 Duty 5 (`fleetd-bones`) Slice C3: goal, follow, asks, outbound, pausedwork,
//! saiddone, retrocomplete, waits, leftovers, discards, and conflict passes.

use crate::clock::{Body, Ctx, Outcome};
use crate::kernel::{clock_hm, secs};
use fleetd_infra::json::decode;
use fleetd_infra::time::{age_m_hm, UtcTimestamp};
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

// 1. goal (fleetd/bones/goal.py)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateState {
    #[serde(rename = "OK")] Ok,
    #[serde(rename = "FAIL")] Fail,
    #[serde(rename = "UNKNOWN")] Unknown,
}

impl GateState {
    pub fn as_str(self) -> &'static str {
        match self { GateState::Ok => "OK", GateState::Fail => "FAIL", GateState::Unknown => "UNKNOWN" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateVerdict {
    #[serde(rename = "PASS")] Pass,
    #[serde(rename = "FAIL")] Fail,
    #[serde(rename = "NOT_YET_MEASURED")] NotYetMeasured,
    #[serde(rename = "SENSOR_STALE")] SensorStale,
}

impl GateVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            GateVerdict::Pass => "PASS", GateVerdict::Fail => "FAIL",
            GateVerdict::NotYetMeasured => "NOT_YET_MEASURED", GateVerdict::SensorStale => "SENSOR_STALE",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GoalCheck {
    pub state: GateState, pub verdict: GateVerdict, pub label: String, pub evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub against: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub carried_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub age_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub sensor_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub owner_seat: Option<String>,
    #[serde(default)] pub measurement: bool,
    #[serde(default)] pub owner: bool,
}

pub fn goal_check(raw_state: &str, label: &str, evidence: &str) -> GoalCheck {
    let norm = match raw_state {
        "done" | "OK" | "PASS" => Some(GateState::Ok),
        "not" | "FAIL" => Some(GateState::Fail),
        "unmeasured" | "UNKNOWN" | "NOT_YET_MEASURED" | "SENSOR_STALE" => Some(GateState::Unknown),
        _ => None,
    };
    let ev = evidence.trim().to_string();
    let (state, verdict, out_ev) = match norm {
        Some(GateState::Ok) if ev.is_empty() => (GateState::Unknown, GateVerdict::NotYetMeasured, "refused: done with no evidence".to_string()),
        Some(GateState::Fail) if ev.is_empty() => (GateState::Unknown, GateVerdict::NotYetMeasured, "refused: not done with no evidence".to_string()),
        None => (GateState::Unknown, GateVerdict::NotYetMeasured, format!("refused: no state '{raw_state}'")),
        Some(st) => {
            let v = match st {
                GateState::Ok => GateVerdict::Pass,
                GateState::Fail => GateVerdict::Fail,
                GateState::Unknown => if raw_state == "SENSOR_STALE" { GateVerdict::SensorStale } else { GateVerdict::NotYetMeasured },
            };
            (st, v, ev)
        }
    };
    GoalCheck {
        state, verdict, label: label.to_string(), evidence: out_ev,
        against: None, carried_from: None, age_s: None, sensor_owner: None, owner_seat: None,
        measurement: false, owner: false,
    }
}

pub fn counts_in_gate(c: &GoalCheck) -> bool { !c.measurement && !c.owner }

pub fn goal_status(checks: &[GoalCheck]) -> (GateState, usize, usize, usize) {
    let gates: Vec<&GoalCheck> = checks.iter().filter(|c| counts_in_gate(c)).collect();
    let n = gates.len();
    let done = gates.iter().filter(|c| c.state == GateState::Ok).count();
    let unread = gates.iter().filter(|c| c.state == GateState::Unknown).count();
    let st = if gates.iter().any(|c| c.state == GateState::Fail) { GateState::Fail }
        else if n == 0 || unread > 0 { GateState::Unknown }
        else { GateState::Ok };
    (st, done, n, unread)
}

pub fn goal_verdict_of(checks: &[GoalCheck]) -> GateVerdict {
    let gates: Vec<&GoalCheck> = checks.iter().filter(|c| counts_in_gate(c)).collect();
    if gates.is_empty() { return GateVerdict::NotYetMeasured; }
    for v in [GateVerdict::Fail, GateVerdict::NotYetMeasured, GateVerdict::SensorStale] {
        if gates.iter().any(|c| c.verdict == v) { return v; }
    }
    GateVerdict::Pass
}

pub fn goal_current_blocker(key: &str, checks: &[GoalCheck], catalog_owner: Option<&str>) -> Option<String> {
    let first = checks.iter().find(|c| c.state == GateState::Fail && counts_in_gate(c))?;
    let owner = first.owner_seat.as_deref().or(catalog_owner).unwrap_or(key);
    let label = if first.label.is_empty() { key } else { &first.label };
    Some(format!("{label}: {} (owner: {owner})", clip_str(&first.evidence, 220)))
}

pub fn goal_carried_sources(checks: &[GoalCheck]) -> Vec<String> {
    let set: BTreeSet<String> = checks.iter().filter(|c| counts_in_gate(c))
        .filter_map(|c| c.carried_from.clone()).filter(|s| !s.is_empty()).collect();
    set.into_iter().collect()
}

// 2. follows (fleetd/bones/follows.py)
pub const FOLLOW_CLOSED: [&str; 2] = ["done", "abandoned"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FollowRecord {
    pub id: String, pub kind: Option<String>, pub owner: Option<String>, pub state: Option<String>,
    pub due: Option<f64>, pub recheck_s: Option<f64>, pub title: Option<String>, pub next: Option<String>,
    pub priority: Option<Value>, pub refs: Option<Value>, pub closed: Option<Value>, pub ev: Option<Value>,
    pub by: Option<String>, pub placed: Option<Value>, pub about: Option<Value>, pub at: f64,
}

#[derive(Clone, Debug, Default)]
pub struct FollowState { pub records: BTreeMap<String, FollowRecord> }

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

pub fn apply_follow(state: &mut FollowState, rec: FollowRecord) { state.records.insert(rec.id.clone(), rec); }

pub fn open_follows<'a>(state: &'a FollowState, owner: Option<&str>) -> Vec<&'a FollowRecord> {
    state.records.values().filter(|r| {
        r.state.as_deref().is_none_or(|s| !FOLLOW_CLOSED.contains(&s))
            && owner.is_none_or(|o| r.owner.as_deref() == Some(o))
    }).collect()
}

pub fn query_follows(state: &FollowState, args: &[String]) -> Vec<String> {
    let owner = flag_str(args, "--owner");
    let mut rows: Vec<&FollowRecord> = if args.iter().any(|a| a == "--all") {
        state.records.values().collect()
    } else {
        open_follows(state, owner)
    };
    if let Some(o) = owner { rows.retain(|r| r.owner.as_deref() == Some(o)); }
    if args.iter().any(|a| a == "--late") { rows.retain(|r| r.state.as_deref() == Some("late")); }
    rows.sort_by(|a, b| a.due.unwrap_or(f64::INFINITY).total_cmp(&b.due.unwrap_or(f64::INFINITY)).then_with(|| a.id.cmp(&b.id)));
    let all_open = open_follows(state, None);
    let late_count = all_open.iter().filter(|r| r.state.as_deref() == Some("late")).count();
    let mut out = vec![format!("follow: {} open, {} late", all_open.len(), late_count)];
    for r in rows.into_iter().take(60) {
        let due_str = r.due.map_or_else(|| "-".to_string(), |d| clock_day_hm(Some(d)));
        let label_clip: String = r.title.as_deref().or(r.next.as_deref()).unwrap_or("").chars().take(80).collect();
        out.push(format!(
            "  {:<12} {:<9} @{:<16} due {}  {}",
            r.id, r.state.as_deref().unwrap_or("None"), r.owner.as_deref().unwrap_or("-"), due_str, label_clip
        ));
    }
    out
}

pub struct FollowProjection { pub state: FollowState }

impl FollowProjection {
    pub fn new() -> Self { Self { state: FollowState::default() } }
}

impl Default for FollowProjection {
    fn default() -> Self { Self::new() }
}

impl Body for FollowProjection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let mut changed = false;
        for (_, delta) in &ctx.deltas {
            if delta.reset { self.state.records.clear(); changed = true; }
            for raw in delta.bytes.split(|b| *b == b'\n') {
                if let Some(rec) = std::str::from_utf8(raw).ok().and_then(|l| decode_follow(l, now)) {
                    apply_follow(&mut self.state, rec);
                    changed = true;
                }
            }
        }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> { Some(query_follows(&self.state, args)) }
}

// 3. asks (fleetd/bones/asks.py)
pub const ASK_RETAIN_HORIZONS: f64 = 2.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskStatus { Open, Met, Declined }

impl AskStatus {
    pub fn as_str(&self) -> &'static str {
        match self { AskStatus::Open => "open", AskStatus::Met => "met", AskStatus::Declined => "declined" }
    }
}

#[derive(Clone, Debug)]
pub struct AskReply {
    pub id: String, pub from: String, pub asks: Vec<String>, pub shas: Vec<String>,
    pub lane: Option<String>, pub ruling: bool, pub decline: bool, pub rebound: bool, pub at: f64,
}

#[derive(Clone, Debug)]
pub struct AskRecord {
    pub id: String, pub from: String, pub to: Vec<String>, pub via: Vec<String>,
    pub lanes: Vec<(String, String)>, pub at: f64, pub state: AskStatus, pub by: Option<String>,
    pub closed_at: Option<f64>, pub rebound: bool, pub decliner: Option<String>,
    pub unseen: Option<(String, String, f64)>,
}

#[derive(Clone, Debug, Default)]
pub struct AsksState { pub asks: BTreeMap<String, AskRecord>, pub orphans: BTreeMap<String, Vec<AskReply>> }

pub enum AskEvent {
    Posted { id: String, from: String, to: Vec<String>, lanes: Vec<(String, String)>, at: f64 },
    Reply(AskReply),
    Rerouted { id: String, seats: Vec<String> },
    Committed { ask: String, sha: String, lane: String, at: f64 },
    Landed { ask: String, sha: String, lane: Option<String>, at: f64 },
    Unseen { ask: String, lane: String, why: String, at: f64 },
    Readable { ask: String },
}

fn judge_ask(rec: &mut AskRecord, reply: &AskReply) {
    if rec.state != AskStatus::Open || (!rec.to.contains(&reply.from) && !rec.via.contains(&reply.from)) { return; }
    if let Some(first_sha) = reply.shas.first() {
        let short: String = first_sha.chars().take(12).collect();
        let lane_tail = reply.lane.as_deref().map_or(String::new(), |l| format!(" on {l}"));
        rec.state = AskStatus::Met;
        rec.by = Some(format!("@{} replied {} naming {short}{lane_tail}", reply.from, reply.id));
    } else if reply.ruling {
        rec.state = AskStatus::Met;
        rec.by = Some(format!("@{} ruled on it in {}", reply.from, reply.id));
    } else if reply.decline {
        rec.state = AskStatus::Declined;
        rec.by = Some(format!("@{} declined it in {}", reply.from, reply.id));
        rec.rebound = reply.rebound;
        rec.decliner = Some(reply.from.clone());
    }
    rec.closed_at = Some(reply.at);
}

fn open_ask_mut<'a>(state: &'a mut AsksState, id: &str) -> Option<&'a mut AskRecord> {
    state.asks.get_mut(id).filter(|r| r.state == AskStatus::Open)
}

pub fn apply_ask_event(state: &mut AsksState, ev: AskEvent, horizon_hours: f64) {
    match ev {
        AskEvent::Posted { id, from, to, lanes, at } => {
            if state.asks.contains_key(&id) { return; }
            let mut rec = AskRecord {
                id: id.clone(), from, to, via: Vec::new(), lanes, at, state: AskStatus::Open,
                by: None, closed_at: None, rebound: false, decliner: None, unseen: None,
            };
            if let Some(replies) = state.orphans.remove(&id) {
                for r in &replies { judge_ask(&mut rec, r); }
            }
            state.asks.insert(id, rec);
            let cut = at - ASK_RETAIN_HORIZONS * horizon_hours * 3600.0;
            state.asks.retain(|_, r| r.at >= cut);
            state.orphans.retain(|_, rows| rows.iter().any(|r| r.at >= cut));
        }
        AskEvent::Reply(reply) => {
            for aid in &reply.asks {
                match state.asks.get_mut(aid) {
                    None => state.orphans.entry(aid.clone()).or_default().push(reply.clone()),
                    Some(rec) if reply.at >= rec.at => judge_ask(rec, &reply),
                    Some(_) => {}
                }
            }
        }
        AskEvent::Rerouted { id, seats } => {
            if let Some(rec) = open_ask_mut(state, &id) {
                let mut set: BTreeSet<String> = rec.via.iter().cloned().collect();
                set.extend(seats);
                rec.via = set.into_iter().collect();
            }
        }
        AskEvent::Committed { ask, sha, lane, at } => {
            if let Some(rec) = open_ask_mut(state, &ask) {
                let short: String = sha.chars().take(12).collect();
                rec.state = AskStatus::Met;
                rec.by = Some(format!("commit {short} on {lane}"));
                rec.closed_at = Some(at);
                rec.unseen = None;
            }
        }
        AskEvent::Landed { ask, sha, lane, at } => {
            if let Some(rec) = open_ask_mut(state, &ask) {
                let short: String = sha.chars().take(12).collect();
                let ln = lane.as_deref().unwrap_or("its lane");
                rec.state = AskStatus::Met;
                rec.by = Some(format!("landed {short} on {ln}"));
                rec.closed_at = Some(at);
            }
        }
        AskEvent::Unseen { ask, lane, why, at } => {
            if let Some(rec) = open_ask_mut(state, &ask) { rec.unseen = Some((lane, why, at)); }
        }
        AskEvent::Readable { ask } => {
            if let Some(rec) = open_ask_mut(state, &ask) { rec.unseen = None; }
        }
    }
}

pub fn open_asks<'a>(state: &'a AsksState, now: f64, horizon_s: f64, seat: Option<&str>) -> Vec<&'a AskRecord> {
    let mut out: Vec<&AskRecord> = state.asks.values()
        .filter(|r| r.state == AskStatus::Open && (now - r.at) <= horizon_s && seat.is_none_or(|s| r.from == s))
        .collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    out
}

pub fn unmet_asks<'a>(state: &'a AsksState, now: f64, window_s: f64, horizon_s: f64, seat: Option<&str>) -> Vec<&'a AskRecord> {
    open_asks(state, now, horizon_s, seat).into_iter().filter(|r| (now - r.at) >= window_s).collect()
}

pub fn asks_phrase(state: &AsksState, now: f64, window_s: f64, horizon_s: f64, seat: Option<&str>) -> Option<String> {
    let late = unmet_asks(state, now, window_s, horizon_s, seat);
    let first = late.first()?;
    Some(format!("asks with no first commit: {} (oldest {}m: {})", late.len(), ((now - first.at) / 60.0).floor() as i64, first.id))
}

pub fn query_asks(state: &AsksState, args: &[String], now: f64, window_s: f64, horizon_s: f64) -> Vec<String> {
    let seat = flag_str(args, "--seat");
    let late = unmet_asks(state, now, window_s, horizon_s, seat);
    let open = open_asks(state, now, horizon_s, seat);
    let mut rows: Vec<&AskRecord> = if args.iter().any(|a| a == "--all") {
        state.asks.values().filter(|r| seat.is_none_or(|s| r.from == s)).collect()
    } else {
        open.clone()
    };
    rows.sort_by(|a, b| a.at.total_cmp(&b.at));
    let seat_tail = seat.map_or(String::new(), |s| format!(" (asked by @{s})"));
    let mut out = vec![format!(
        "asks with no first commit past {}m: {}; open: {}{seat_tail}",
        (window_s / 60.0).floor() as i64, late.len(), open.len()
    )];
    for r in &rows[rows.len().saturating_sub(60)..] {
        let lanes = if r.lanes.is_empty() {
            "no lane named".to_string()
        } else {
            r.lanes.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>().join(",")
        };
        let mut tail = r.by.clone().unwrap_or_else(|| format!("open {}m", ((now - r.at) / 60.0).floor() as i64));
        if let Some((_, why, _)) = &r.unseen {
            if r.by.is_none() { tail.push_str(&format!("; UNSEEN: {why}")); }
        }
        let to = r.to.iter().map(|t| format!("@{t}")).collect::<Vec<_>>().join(",");
        out.push(format!("  {} {} @{} -> {to}  [{lanes}] {}: {tail}", clock_day_hm(Some(r.at)), r.id, r.from, r.state.as_str()));
    }
    out
}

// 4. outbound (fleetd/bones/outbound.py)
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

#[derive(Clone, Debug)]
pub struct RefusedRun {
    pub since: f64, pub last: f64, pub failed: u64, pub held: u64,
    pub gates: Vec<String>, pub cause: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SendMemory {
    pub read_at: Option<f64>, pub rested: Option<String>, pub reading: Option<String>,
    pub last_ok: Option<f64>, pub refused: Option<RefusedRun>,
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

/// Parse `"due [by|at] YYYY-MM-DDTHH:MM[:SS]Z"`, `"due [in] N m|mins|minutes|h|hrs|hours"`,
/// or `"due [by|at] HH:MM Z|UTC"` from ask text.
pub fn outbound_due_at(text: &str, at: f64) -> Option<f64> {
    let words: Vec<&str> = text.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        if !w.trim_matches(|c: char| !c.is_alphanumeric()).eq_ignore_ascii_case("due") { continue; }
        let mut j = i + 1;
        if words.get(j).is_some_and(|n| matches!(n.to_ascii_lowercase().as_str(), "by" | "at" | "in")) { j += 1; }
        let Some(tok) = words.get(j) else { continue };
        let clean = tok.trim_end_matches([',', '.', ';', ')', ':']);
        if clean.len() >= 17 && (clean.ends_with('Z') || clean.ends_with('z')) && clean.contains('T') {
            if let Some(got) = UtcTimestamp::parse_iso_utc(clean).map(UtcTimestamp::as_unix_f64).filter(|&g| g > at) {
                return Some(got);
            }
        }
        let digits_len = clean.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len > 0 && digits_len <= 4 {
            let num: u64 = clean[..digits_len].parse().unwrap_or(0);
            let rest = &clean[digits_len..];
            let unit = if !rest.is_empty() {
                Some(rest.to_ascii_lowercase())
            } else {
                words.get(j + 1).map(|u| u.trim_end_matches(|c: char| !c.is_alphabetic()).to_ascii_lowercase())
            };
            if num > 0 {
                if let Some(m) = unit.as_deref().and_then(|u| match u {
                    "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
                    "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600.0),
                    _ => None,
                }) {
                    return Some(at + (num as f64) * m);
                }
            }
        }
        let clock_raw = clean.strip_suffix('Z').or_else(|| clean.strip_suffix('z'))
            .or_else(|| clean.strip_suffix("UTC")).or_else(|| clean.strip_suffix("utc"));
        let has_utc = clock_raw.is_some()
            || words.get(j + 1).is_some_and(|u| matches!(u.to_ascii_uppercase().trim_end_matches(|c: char| !c.is_alphabetic()), "Z" | "UTC"));
        if has_utc {
            if let Some((hs, ms)) = clock_raw.unwrap_or(clean).split_once(':') {
                if let (Ok(h), Ok(m)) = (hs.parse::<u32>(), ms.parse::<u32>()) {
                    if h < 24 && m < 60 {
                        let got = (at - at.rem_euclid(86400.0)) + (h as f64) * 3600.0 + (m as f64) * 60.0;
                        return Some(if got > at { got } else { got + 86400.0 });
                    }
                }
            }
        }
    }
    None
}

#[derive(Clone, Debug, Default)]
pub struct SendSample {
    pub at: f64, pub last_ok: Option<f64>, pub count: u64, pub held: u64,
    pub trying_last: Option<f64>, pub since: Option<f64>, pub gates: Vec<String>,
    pub cause: Option<String>, pub rested: Option<String>, pub reading: Option<String>,
}

pub fn outbound_remember_send(state: &mut OutboundState, seat: &str, sample: SendSample) {
    let rec = state.send.entry(seat.to_lowercase()).or_default();
    rec.read_at = Some(sample.at);
    rec.rested = sample.rested;
    rec.reading = sample.reading;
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
    (None, format!("no request of it in the api window (bones.seathealth.api_window_s, read {})", clock_hm(rec.read_at)))
}

pub fn outbound_alive(state: &OutboundState, seat: &str, now: f64, window_s: f64, look_s: f64, refused_min: u64) -> (Option<bool>, String) {
    let key = seat.to_lowercase();
    let (flag, words) = outbound_send_state(state, &key, now, refused_min);
    if flag.is_some() { return (Some(false), words); }
    let (idle, rec) = (state.idle.get(&key), state.send.get(&key));
    if let Some(ir) = idle.filter(|ir| ir.listening == Some(true) && (now - ir.at) <= 3.0 * look_s) {
        return (Some(true), format!("Listening (read {})", clock_hm(Some(ir.at))));
    }
    if let Some(ok) = rec.and_then(|sr| sr.last_ok).filter(|&ok| (now - ok) <= window_s) {
        return (Some(true), format!("working (a request went through at {})", clock_hm(Some(ok))));
    }
    if idle.is_none_or(|ir| ir.listening.is_none()) && rec.is_none() {
        return (None, "no idle-seat or api reading of it".into());
    }
    (Some(false), format!("not Listening and no request through in {}", age_m_hm(window_s)))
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

// 5. pausedwork (fleetd/bones/pausedwork.py)
pub const PAUSED_OPEN_STATUSES: [&str; 2] = ["open", "in_progress"];
pub const CLAIM_REF_PREFIX: &str = "claim:";

#[derive(Clone, Debug)]
pub struct TaskRowInput {
    pub id: String, pub status: String, pub owner: String, pub refs: Vec<String>, pub claimed_at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DryHolder {
    pub seat: String, pub family: String, pub mode: String, pub why: Option<String>, pub rows: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StalledClaim { pub id: String, pub seat: String, pub claimed_at: f64, pub why: String }

pub fn dry_holders<F, D>(rows: &[TaskRowInput], mut family_of: F, mut dry_of: D) -> (BTreeMap<String, DryHolder>, Vec<String>)
where F: FnMut(&str) -> Option<String>, D: FnMut(&str) -> (bool, String, Option<String>) {
    let (mut held, mut unread) = (BTreeMap::<String, DryHolder>::new(), Vec::new());
    let (mut families, mut modes) = (BTreeMap::<String, Option<String>>::new(), BTreeMap::<String, (bool, String, Option<String>)>::new());
    for r in rows.iter().filter(|r| PAUSED_OPEN_STATUSES.contains(&r.status.as_str()) && !r.owner.is_empty()) {
        let key = r.owner.to_lowercase();
        if let Some(h) = held.get_mut(&key) { h.rows.push(r.id.clone()); continue; }
        let fam = families.entry(r.owner.clone()).or_insert_with(|| family_of(&r.owner)).clone();
        let Some(family) = fam.filter(|f| !f.is_empty()) else { unread.push(format!("{}: no family read", r.owner)); continue };
        let (dry, mode, why) = modes.entry(family.clone()).or_insert_with(|| dry_of(&family)).clone();
        if dry { held.insert(key, DryHolder { seat: r.owner.clone(), family, mode, why, rows: vec![r.id.clone()] }); }
    }
    (held, unread)
}

pub fn stalled_claims<T, L, R>(
    rows: &[TaskRowInput], now: f64, after_s: f64, mut tip_of: T, mut landed: L, mut releasable: R,
) -> (Vec<StalledClaim>, Vec<String>, Vec<StalledClaim>)
where T: FnMut(&str, &str) -> (Option<String>, Option<String>), L: FnMut(&str) -> Option<bool>, R: FnMut(&str) -> Option<bool> {
    let (mut out, mut unread, mut unreleasable) = (Vec::new(), Vec::new(), Vec::new());
    for r in rows.iter().filter(|r| PAUSED_OPEN_STATUSES.contains(&r.status.as_str()) && !r.owner.is_empty()) {
        let Some(mark) = r.refs.iter().find(|x| x.starts_with(CLAIM_REF_PREFIX)) else { continue };
        let tail = &mark[CLAIM_REF_PREFIX.len()..];
        let seat = if tail.is_empty() { &r.owner } else { tail };
        let Some(at) = r.claimed_at else { unread.push(format!("{}: claim clock unread", r.id)); continue };
        if (now - at) < after_s { continue; }
        let (tip, why) = tip_of(&r.id, seat);
        if tip.is_none() {
            if let Some(w) = why { unread.push(format!("{}: {w}", r.id)); continue; }
            if landed(&r.id) == Some(true) { continue; }
            if releasable(&r.id) == Some(false) {
                unreleasable.push(StalledClaim { id: r.id.clone(), seat: seat.to_string(), claimed_at: at, why: "no live verb can release this row".into() });
                continue;
            }
            out.push(StalledClaim {
                id: r.id.clone(), seat: seat.to_string(), claimed_at: at,
                why: format!("claimed {} min ago with no pushed lane tip", ((now - at) / 60.0).floor() as i64),
            });
        }
    }
    (out, unread, unreleasable)
}

pub mod checks;
pub mod rust_alone;
pub use checks::*;
