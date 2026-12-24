//! Not here yet: the rest door itself: duty 2 withholds `mark_ordered`/`end_ordered` until duty 9's roster seam
//! (fleetd-seats duty.rs), so an unbound door rests nobody and the job says so.

use crate::capacity::Inputs;
use crate::modes::{self, Mode};
use crate::settings::Settings;
use crate::words::{self, Budget, State};
use fleetd_bones::clock::{Body, Ctx, Outcome};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const PASS_ID: &str = "timer:kernel:tick:family-rest";
pub const PASS_DOC: &str = "the family rest: a pace-tight family's lanes go to its top problem's seat first, and every other split seat left with no lane rests until the meter shows room";
pub const DERIVED: &str = "family-lanes-derived.json";
pub const RECORD: &str = fleetd_bones::lane_passes::FAMILY_REST_RECORD;
pub const REST_BY: &str = "family-lanes";
pub const REST_ROLE: &str = "derived";
const HARD_STOPS: [&str; 2] = ["WALLED", "RESERVED"];
const PLAN_KEY: &str = "subagent_cap.family_plan_lanes";

/// `top(seats)` -> {seat, row, title, priority} of the top-ranked open row one of `seats` holds, or {seat: null, why}.
pub type Top = Arc<dyn Fn(&[String]) -> Value + Send + Sync>;
/// `minute(seats, now)` -> the plan-pace reading of the split seats' per-minute key, or None when none draws on one.
pub type Minute = Arc<dyn Fn(&[String], f64) -> Option<Value> + Send + Sync>;
pub type Activity = Arc<dyn Fn(&[String], f64) -> crate::proxy429::SeatActivity + Send + Sync>;
pub const ACTIVE_KEY: &str = "subagent_cap.family_lanes_active_share";

pub trait RestDoor: Send + Sync {
    fn rest(&self, seat: &str, because: &str) -> Result<(), String>;
    /// End the rest this job wrote.
    fn end(&self, seat: &str, because: &str) -> Result<(), String>;
    fn busy(&self, seat: &str) -> Option<String>;
    fn after_rest(&self, seat: &str) -> fleetd_seats::duty::AfterRest;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Priority {
    pub mode: &'static str,
    pub why: String,
    pub seat: Option<String>,
    pub row: Option<String>,
    pub title: Option<String>,
    pub rest: Vec<String>,
    pub fresh: bool,
    pub paced: bool,
    pub splits: u64,
    pub lanes: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Fam {
    pub family: String,
    pub state: State,
    pub override_by: Option<String>,
    pub basis: Option<String>,
    pub floor: Option<u64>,
    pub ceiling: Option<u64>,
    /// The enforced N, and the word's own.
    pub budget: Option<u64>,
    pub word_budget: Option<u64>,
    pub weights: Vec<(String, u64)>,
    /// Seats read idle (weight 0 until they spend).
    pub idle: BTreeMap<String, String>,
    pub shares: BTreeMap<String, u64>,
    /// word | override | derived | kept | plan.
    pub source: &'static str,
    pub derived: Option<Map<String, Value>>,
    pub priority: Priority,
}

impl Fam {
    /// The budget word over its members (the split's weights, then the family's own seats, less the register's gone).
    pub fn new(b: &Budget, members: Vec<(String, u64)>) -> Fam {
        let live = b.state == State::Active && b.budget.is_some() && b.why.is_none();
        let mut fam = Fam {
            family: b.family.clone(), state: b.state, override_by: b.override_by.clone(), basis: b.basis.clone(),
            floor: b.floor, ceiling: b.ceiling, budget: b.budget, word_budget: b.budget,
            weights: if live { members } else { b.weights.clone() }, idle: BTreeMap::new(), shares: BTreeMap::new(),
            source: "word", derived: None, priority: Priority::default(),
        };
        if live {
            fam.shares = words::split(b.budget.unwrap_or(0), &fam.spending()).into_iter().collect();
        }
        fam
    }

    pub fn spending(&self) -> Vec<(String, u64)> {
        self.weights.iter().map(|(s, w)| (s.clone(), if self.idle.contains_key(s) { 0 } else { *w })).collect()
    }

    pub(crate) fn read_idle(&mut self, read: &BTreeMap<String, (Option<bool>, String)>) {
        let weighted = || self.weights.iter().filter(|(_, w)| *w > 0).filter_map(|(s, _)| read.get(s).map(|r| (s, r)));
        self.idle = if weighted().any(|(_, r)| r.0 == Some(true)) {
            weighted().filter(|(_, r)| r.0 == Some(false)).map(|(s, r)| (s.clone(), r.1.clone())).collect()
        } else {
            BTreeMap::new()
        };
        if let Some(n) = self.budget.filter(|_| self.state == State::Active) {
            self.shares = words::split(n, &self.spending()).into_iter().collect();
        }
    }

    pub fn among(&self) -> String {
        let on: Vec<String> = self.spending().into_iter().filter(|(_, w)| *w > 0).map(|(s, _)| s).collect();
        let mut said = format!("among {}", if on.is_empty() { "no seat".to_owned() } else { on.join(", ") });
        if !self.idle.is_empty() {
            let idle: Vec<String> = self.idle.iter().map(|(s, why)| format!("{s} ({why})")).collect();
            said += &format!("; idle, 0 until it spends: {}", idle.join(", "));
        }
        said
    }
}

fn pct(v: Option<f64>) -> String {
    v.map_or_else(|| "UNKNOWN".to_owned(), |v| format!("{v:.2}%/h"))
}

fn text(v: &Value) -> Option<String> {
    // A Map's index panics on a missing key; every caller passes a value it read with `get`.
    v.as_str().map(str::to_owned)
}

pub fn priority_split(n: u64, weights: &[(String, u64)], top: &str) -> BTreeMap<String, u64> {
    let w_top = weights.iter().find(|(s, _)| s == top).map_or(0, |(_, w)| *w);
    let first = n.min(w_top);
    let others: Vec<(String, u64)> = weights.iter().filter(|(s, _)| s != top).cloned().collect();
    let mut out: BTreeMap<String, u64> = words::split(n - first, &others).into_iter().collect();
    out.insert(top.to_owned(), first);
    weights.iter().map(|(s, _)| (s.clone(), out.get(s).copied().unwrap_or(0))).collect()
}

pub fn apply_derived(fam: &mut Fam, entry: Option<&Map<String, Value>>) {
    fam.word_budget = fam.budget;
    fam.derived = entry.cloned();
    let lanes = entry.and_then(|e| e.get("lanes")).and_then(Value::as_u64);
    fam.source = if fam.state != State::Active {
        "word"
    } else if fam.override_by.is_some() {
        "override"
    } else if let Some(lanes) = lanes {
        fam.budget = Some(lanes);
        fam.shares = words::split(lanes, &fam.spending()).into_iter().collect();
        match entry.and_then(|e| e.get("state")).and_then(Value::as_str) {
            Some("derived") => "derived",
            Some("plan") => "plan",
            _ => "kept",
        }
    } else {
        "word"
    };
    prioritize(fam);
}

pub fn prioritize(fam: &mut Fam) {
    let entry = fam.derived.clone().unwrap_or_default();
    let top = entry.get("top").and_then(Value::as_object).cloned().unwrap_or_default();
    let weights = fam.spending();
    let seats: Vec<String> = weights.iter().map(|(s, _)| s.clone()).collect();
    let splits: u64 = weights.iter().map(|(_, w)| w).sum();
    let seat = top.get("seat").and_then(Value::as_str).filter(|s| seats.iter().any(|x| x == s)).map(str::to_owned);
    let read = entry.get("pace_read").and_then(Value::as_object);
    let src = fam.source;
    let mut got = Priority {
        mode: "even", why: String::new(), row: seat.as_ref().and_then(|_| top.get("row")).and_then(text),
        title: seat.as_ref().and_then(|_| top.get("title")).and_then(text), seat: seat.clone(), rest: Vec::new(),
        fresh: src == "derived" || read.is_some(), paced: read.is_some(), splits, lanes: fam.budget,
    };
    let n = fam.budget.unwrap_or(0);
    let counted = matches!(src, "derived" | "kept");
    let by_count = counted && n < splits;
    let (burn, allowed) = read.map_or((None, None), |r| (r.get("burn_pct_h").and_then(Value::as_f64), r.get("allowed").and_then(Value::as_f64)));
    let by_pace = read.is_some_and(|r| r.get("tight").and_then(Value::as_bool) == Some(true));
    if fam.state != State::Active {
        got.why = format!("the budget is {}", fam.state.word());
    } else if src == "override" {
        got.why = "OVERRIDE: the typed N stands, and its split with it".into();
    } else if !by_count && !by_pace {
        got.why = if counted {
            format!("room: {n} derived lanes >= {splits} split lanes")
        } else if read.is_some() {
            format!("room: pool pace {} within {} sustainable (lane count UNKNOWN)", pct(burn), pct(allowed))
        } else {
            "pace UNKNOWN: priority needs a measured pace".into()
        };
        if counted && read.is_some() {
            got.why += &format!("; pool pace {} within {} sustainable", pct(burn), pct(allowed));
        }
    } else {
        let tight: Vec<String> = [
            by_count.then(|| format!("{n} derived < {splits} split lanes")),
            by_pace.then(|| format!("pool pace {} over {} sustainable", pct(burn), pct(allowed))),
        ].into_iter().flatten().collect();
        let tight = tight.join("; ");
        match &seat {
            None => {
                let why = top.get("why").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
                    top.get("seat").and_then(Value::as_str).map_or("no rank recorded".into(), |s| format!("its top row is {s}'s"))
                });
                got.why = format!("tight ({tight}) but no split seat holds a ranked open row ({why})");
            }
            Some(seat) => {
                if by_pace {
                    let w_seat = weights.iter().find(|(s, _)| s == seat).map_or(0, |(_, w)| *w);
                    let keep = if by_count { n.min(w_seat) } else { fam.shares.get(seat).copied().unwrap_or(0) };
                    fam.shares = seats.iter().map(|s| (s.clone(), if s == seat { keep } else { 0 })).collect();
                } else {
                    fam.shares = priority_split(n, &weights, seat);
                }
                got.rest = seats.iter()
                    .filter(|s| *s != seat && fam.shares.get(*s) == Some(&0) && !fam.idle.contains_key(*s))
                    .cloned().collect();
                got.mode = "priority";
                got.why = format!("tight: {tight}{}", if got.fresh { "" } else { " (kept from the last measured pace)" });
            }
        }
    }
    fam.priority = got;
}

pub fn rest_because(fam: &Fam) -> String {
    let entry = fam.derived.clone().unwrap_or_default();
    let read = entry.get("pace_read").and_then(Value::as_object).cloned().unwrap_or_default();
    let pr = &fam.priority;
    let lanes: u64 = fam.shares.values().sum();
    let title = pr.title.as_deref().map_or_else(String::new, |t| {
        format!(" ({})", t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect::<String>())
    });
    let said = format!(
        "pace {} over {} sustainable leaves {lanes} of {} split lanes; they go to {} for {}{title}, so this seat rests until the meter shows room",
        pct(read.get("burn_pct_h").and_then(Value::as_f64)), pct(read.get("allowed").and_then(Value::as_f64)), pr.splits,
        pr.seat.as_deref().unwrap_or("None"), pr.row.as_deref().unwrap_or("None"));
    format!("family lanes {}: {said}", fam.family).chars().take(400).collect()
}

/// A seat's rest as the plan reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    pub by: Option<String>,
    pub because: Option<String>,
    pub over: bool,
}

pub fn rest_ours(h: &Held) -> bool {
    h.by.as_deref() == Some(REST_BY) && h.because.as_deref().unwrap_or("").starts_with("family lanes ")
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Rest,
    Defer,
    Adopt,
    End,
    Forget,
}

pub fn rest_plan(fams: &BTreeMap<String, Fam>, rested: &BTreeMap<String, Value>,
                 current: &dyn Fn(&str) -> Result<Option<Held>, String>, busy: &dyn Fn(&str) -> Option<String>)
                 -> Vec<(Step, String, String, String)> {
    let (mut steps, mut want, mut hold, mut why_of) = (Vec::new(), BTreeMap::new(), Vec::new(), BTreeMap::new());
    for (family, fam) in fams {
        let pr = &fam.priority;
        why_of.insert(family.clone(), if pr.why.is_empty() { "no priority".to_owned() } else { pr.why.clone() });
        let has_entry = fam.derived.as_ref().is_some_and(|e| !e.is_empty());
        if fam.state == State::Active && fam.override_by.is_none() && has_entry && !pr.fresh {
            hold.push(family.clone());
            continue;
        }
        if pr.mode == "priority" && pr.fresh && pr.paced {
            for seat in &pr.rest {
                want.entry(seat.clone()).or_insert_with(|| (family.clone(), rest_because(fam)));
            }
        }
    }
    for (seat, (family, because)) in &want {
        if rested.contains_key(seat) {
            continue;
        }
        let Ok(held) = current(seat) else { continue };
        match held.filter(|h| !h.over) {
            None => match busy(seat) {
                None => steps.push((Step::Rest, seat.clone(), family.clone(), because.clone())),
                Some(why) => steps.push((Step::Defer, seat.clone(), family.clone(),
                                         format!("{seat} is not idle ({why}): its rest waits for a pass that reads it idle"))),
            },
            Some(live) if rest_ours(&live) => steps.push((Step::Adopt, seat.clone(), family.clone(), because.clone())),
            Some(_) => {}
        }
    }
    for (seat, entry) in rested {
        let family = entry.get("family").and_then(Value::as_str).unwrap_or("").to_owned();
        if hold.contains(&family) || want.contains_key(seat) {
            continue;
        }
        let Ok(held) = current(seat) else { continue };
        let lift = why_of.get(&family).cloned().unwrap_or_else(|| format!("{family} keeps no family budget now"));
        let ours = held.filter(|h| !h.over).is_some_and(|h| rest_ours(&h));
        steps.push((if ours { Step::End } else { Step::Forget }, seat.clone(), family, lift));
    }
    steps
}

pub fn plan_lanes(family: &str, s: &Settings) -> Option<(u64, String)> {
    for word in s.words(PLAN_KEY) {
        let Some((fam, rest)) = word.split_once('=') else { continue };
        let mut parts = rest.split(':');
        let head = parts.next().unwrap_or("");
        let Ok(n) = head.parse::<u64>() else { continue };
        if fam != family || !head.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let basis = parts.find_map(|c| c.strip_prefix("basis=")).filter(|b| !b.is_empty());
        return Some((n, format!("{n} in {PLAN_KEY}{}", basis.map_or_else(String::new, |b| format!(" ({b})")))));
    }
    None
}

fn num(s: &Settings, key: &str, default: f64) -> f64 {
    s.number(key).unwrap_or(default)
}

fn floor_ceiling(fam: &Fam, s: &Settings) -> (i64, i64) {
    (fam.floor.map_or_else(|| num(s, "subagent_cap.family_lanes_floor", 1.0) as i64, |f| f as i64),
     fam.ceiling.map_or_else(|| num(s, "subagent_cap.family_lanes_ceiling", 15.0) as i64, |c| c as i64))
}

pub(crate) fn ago(then: Option<f64>, now: Option<f64>) -> String {
    match (then, now) {
        (Some(t), Some(n)) => format!("{}m ago", ((n - t) / 60.0).max(0.0) as i64),
        _ => "an earlier pass".into(),
    }
}

pub fn pool_row<'a>(fam: &Fam, rows: &'a BTreeMap<String, Mode>, seat_family: &dyn Fn(&str) -> Option<String>, s: &Settings,
                    by_name: bool) -> Result<(String, &'a Mode), String> {
    let shared: BTreeMap<&String, &Mode> = rows.iter().filter(|(f, _)| !f.contains('@')).collect();
    let own = modes::family_word(&fam.family, s);
    if let Some(row) = shared.get(&own).filter(|_| by_name) {
        return Ok((own, row));
    }
    let members: BTreeMap<&String, Vec<String>> = shared.iter().map(|(f, r)| (*f, r.members.iter().map(|m| modes::family_word(m, s)).collect())).collect();
    let (mut hits, mut fams, mut unread) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new(), Vec::new());
    for seat in fam.shares.keys() {
        let word = seat_family(seat).map(|f| modes::family_word(&f, s));
        let named: Vec<String> = match &word {
            Some(w) if by_name && shared.contains_key(w) => vec![w.clone()],
            _ => members.iter().filter(|(_, m)| m.iter().any(|x| x == seat || word.as_deref() == Some(x.as_str()))).map(|(f, _)| (*f).clone()).collect(),
        };
        match &word {
            Some(w) => {
                fams.insert(w.clone());
            }
            None if named.is_empty() => unread.push(seat.clone()),
            None => {}
        }
        hits.extend(named);
    }
    let hits: Vec<String> = hits.into_iter().collect();
    match hits.as_slice() {
        [one] => Ok((one.clone(), shared[one])),
        [] => Err(format!("no pool meter reads for {}{}",
                          if fams.is_empty() { "its seats' family".to_owned() } else { fams.into_iter().collect::<Vec<_>>().join(", ") },
                          if unread.is_empty() { String::new() } else { format!(" (family unread for {})", unread.join(", ")) })),
        many => Err(format!("its seats spend {} pools ({}): no one meter", many.len(), many.join(", "))),
    }
}

fn pool_lanes(fam: &Fam, mut entry: Map<String, Value>, pool: &str, row: &Mode, now: f64, s: &Settings) -> Map<String, Value> {
    let mode = if row.mode.is_empty() { "UNKNOWN".to_owned() } else { row.mode.to_uppercase() };
    let age = row.read_at.map(|r| (now - r).max(0.0) as i64);
    for (k, v) in [("pool", json!(pool)), ("mode", json!(mode)), ("window_lanes", json!(row.window_lanes)), ("pace", json!(row.pace)),
                   ("per_lane", json!(row.per_lane)), ("read_age_s", json!(age)), ("burn_pct_h", json!(row.burn_pct_h)), ("used", json!(row.used))] {
        entry.insert(k.into(), v);
    }
    let hard_mode = HARD_STOPS.contains(&mode.as_str());
    if mode == "UNKNOWN" || (row.window_lanes.is_none() && !hard_mode) {
        let why = [&row.lanes_why, &row.why].into_iter().find(|w| !w.is_empty()).cloned().unwrap_or_else(|| "no window count".into());
        entry.insert("why".into(), json!(format!("pool {pool} mode {mode}: {why}")));
        return entry;
    }
    let max_age = num(s, "subagent_cap.family_lanes_max_read_age_s", 7200.0) as i64;
    if age.is_none_or(|a| a > max_age) {
        entry.insert("why".into(), json!(format!("pool {pool} reading {} old (limit {max_age}s)", age.map_or("UNKNOWN".into(), |a| format!("{a}s")))));
        return entry;
    }
    if let (Some(burn), Some(pace)) = (row.burn_pct_h, row.pace) {
        entry.insert("pace_read".into(), json!({"burn_pct_h": burn, "allowed": pace, "tight": burn > pace, "at": now}));
    }
    let hard = hard_mode || (row.pace.is_some_and(|p| p <= 0.0) && mode != "EMPTY");
    let basis = row.basis.as_str();
    let (n, how) = if hard {
        (0, format!("{mode}, pace {}: no lane (no floor under a reserve)", row.pace.map_or("0".into(), |p| format!("{p:.2}%/h"))))
    } else if basis.starts_with("measured") || basis.starts_with("word:") || mode == "EMPTY" {
        let raw = row.window_lanes.unwrap_or(0);
        if basis.starts_with("measured over") {
            entry.insert("measured".into(), json!({"per_lane": row.per_lane, "at": now, "basis": basis}));
        }
        (raw, format!("{pool} {mode}: allowed {} / {} per lane ({basis}) = {raw}", pct(row.pace), pct(row.per_lane)))
    } else {
        let kept = entry.get("measured").and_then(Value::as_object).cloned();
        let keep_s = num(s, "subagent_cap.family_lanes_per_lane_max_age_s", 86400.0);
        let rate = kept.as_ref().and_then(|k| k.get("per_lane")).and_then(Value::as_f64).filter(|r| *r > 0.0);
        let kept_at = kept.as_ref().and_then(|k| k.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
        let (Some(rate), Some(pace)) = (rate, row.pace) else {
            entry.insert("why".into(), json!(format!("pool {pool} {mode}: pace per lane unmeasured now ({}) and no measured one within {keep_s}s",
                                                     if basis.is_empty() { "no basis" } else { basis })));
            entry.insert("retry".into(), json!(false));
            return entry;
        };
        if now - kept_at > keep_s {
            entry.insert("why".into(), json!(format!("pool {pool} {mode}: pace per lane unmeasured now ({}) and no measured one within {keep_s}s",
                                                     if basis.is_empty() { "no basis" } else { basis })));
            entry.insert("retry".into(), json!(false));
            return entry;
        }
        let mut n = ((pace / rate).max(0.0)) as i64;
        if n == 0 && pace > 0.0 {
            n = 1;
        }
        let kb = kept.as_ref().and_then(|k| k.get("basis")).and_then(Value::as_str).unwrap_or("None").to_owned();
        (n, format!("{pool} {mode}: allowed {} / {} per lane measured {} ({kb}) = {n}", pct(Some(pace)), pct(Some(rate)), ago(Some(kept_at), Some(now))))
    };
    let (floor, ceiling) = floor_ceiling(fam, s);
    let lanes = if hard { n } else { n.min(ceiling).max(floor) };
    let clamp = if lanes == n { String::new() } else { format!("; clamped to {lanes} (floor {floor}, ceiling {ceiling})") };
    for (k, v) in [("lanes", json!(lanes)), ("state", json!("derived")), ("derived_at", json!(now)), ("why", Value::Null), ("retry", json!(false)),
                   ("basis", json!(format!("{how}{clamp}; reading {}m old", age.unwrap_or(0) / 60)))] {
        entry.insert(k.into(), v);
    }
    entry
}

fn count(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| !v.is_boolean() && f.is_finite() && *f >= 0.0)
}

pub(crate) fn budget_lanes(shares: &[f64], counts: &[i64], fill: f64, model: &str) -> Result<i64, String> {
    if shares.len() != 2 {
        return Err(format!("key {model} states no limit on one of its axes"));
    }
    let spenders = counts.iter().sum::<i64>() + counts.len() as i64;
    let share = shares.iter().copied().fold(f64::MIN, f64::max);
    if spenders <= 0 || share <= 0.0 {
        return Err("no tokens spent on the key in the window, so tokens per lane are unmeasured".into());
    }
    Ok(((spenders as f64 * fill / share) as i64 - counts.len() as i64).max(0))
}

pub fn minute_lanes(reading: &Value, seats: &[String], fill: f64) -> Value {
    let missing = |why: String| json!({"lanes": null, "why": format!("missing: {why}")});
    if !reading.is_object() {
        return missing("the per-minute key reading (planpace read nothing)".into());
    }
    let family = reading["family"].as_str().unwrap_or_default();
    let entry = &reading["families"][family];
    let tok = &reading["tokens"];
    let said_why = |v: &Value, or: &str| v.as_str().filter(|w| !w.is_empty()).unwrap_or(or).to_owned();
    if !reading["key"].as_str().is_some_and(|k| !k.is_empty()) || tok["fresh"] != true || !tok["minutes"].as_f64().is_some_and(|m| m != 0.0) {
        return missing(format!("measured tokens per lane on the per-minute key ({})", said_why(&reading["why"], "no fresh whole minute of token rows")));
    }
    let Some(builders) = entry["builders"].as_i64().filter(|b| *b >= 0) else {
        return missing(format!("the child-lane census on the per-minute key ({})", said_why(&entry["why"], "builders unread")));
    };
    let (mut shares, mut said) = (Vec::new(), Vec::new());
    for (axis, name) in [("in_uncached", "uncached_input"), ("out_total", "output")] {
        let got = &tok["axes"][axis];
        let (Some(peak), Some(limit)) = (count(&got["max"]), count(&got["limit"]).filter(|l| *l != 0.0)) else {
            return missing(format!("the documented {name} limit or its measured peak minute"));
        };
        shares.push(peak / limit);
        said.push(format!("{name} peak {} of {}/min", peak as i64, limit as i64));
    }
    let on_key: Vec<&Value> = reading["seats"].as_array().into_iter().flatten().collect();
    let mains = seats.iter().filter(|s| on_key.iter().any(|k| k.as_str() == Some(s.as_str()))).count().max(1);
    let mut counts = vec![0; mains];
    counts[0] = builders;
    let mut lanes = match budget_lanes(&shares, &counts, fill, family) {
        Ok(n) => n,
        Err(why) => return missing(why),
    };
    let mut peak = shares.iter().copied().fold(f64::MIN, f64::max);
    let key = &reading["key_total"];
    if let (Some(kmax), Some(klimit)) = (count(&key["max"]).filter(|m| *m != 0.0), count(&key["limit"]).filter(|l| *l != 0.0)) {
        // The key's all-model total binds every family on it: its peak share counts toward the limit line too.
        let builders_all: f64 = reading["families"].as_object().into_iter().flatten().filter_map(|(_, e)| count(&e["builders"])).sum();
        let everyone = builders_all + on_key.len().max(1) as f64;
        let share = kmax / klimit;
        peak = peak.max(share);
        let room = (everyone * fill / share) as i64 - everyone as i64;
        if builders + room < lanes {
            lanes = (builders + room).max(0);
            said.push(format!("key total peak {} of {}/min binds", kmax as i64, klimit as i64));
        }
    }
    json!({"lanes": lanes, "at": tok["newest"], "at_limit": peak >= fill,
           "basis": format!("per-minute key {}, {family}: {} over {builders} child lanes and {mains} main sessions at {:.0}% fill = {lanes}",
                            reading["key"].as_str().unwrap_or_default(), said.join(", "), 100.0 * fill)})
}

pub fn gone_activity(
    gone: std::collections::BTreeSet<String>,
    proxy: crate::proxy429::ProxyReader,
) -> Activity {
    Arc::new(move |seats: &[String], now: f64| {
        // A seat the census proved gone is idle outright, and its proxy is not asked. Every other seat reads its own
        // proxy's 429 rate over the window (`proxy429`), so a spending seat counts only when it is really spending.
        let live: Vec<String> = seats.iter().filter(|s| !gone.contains(*s)).cloned().collect();
        let mut read: crate::proxy429::SeatActivity =
            if live.is_empty() { crate::proxy429::SeatActivity::new() } else { proxy(&live, now) };
        seats.iter().map(|seat| {
            if gone.contains(seat) {
                (seat.clone(), (Some(false), "no live process".to_owned()))
            } else {
                (seat.clone(), read.remove(seat).unwrap_or_else(|| {
                    (None, "the proxy reader returned no row for this seat".to_owned())
                }))
            }
        }).collect()
    })
}

pub fn minute_reader(held: &crate::resident::Held, seats: &[String], now: f64) -> Option<Value> {
    let provider = held.pace.held["provider"].as_str();
    let mut missing = None;
    for seat in seats {
        let mut got = crate::pace::reading(&held.pace, seat, now, &held.knobs);
        got["provider"] = json!(provider);
        if got["key"].as_str().is_some_and(|k| !k.is_empty()) {
            return Some(got);
        }
        let named = held.pace.records.get(seat).and_then(|r| r.get("provider")).and_then(Value::as_str);
        if provider.is_some() && named == provider && missing.is_none() {
            missing = Some(got);
        }
    }
    missing
}

fn key_lanes(fam: &Fam, mut entry: Map<String, Value>, keyed: &Value, now: f64, s: &Settings) -> Map<String, Value> {
    entry.insert("provider".into(), keyed["provider"].clone());
    entry.insert("pool".into(), json!("per-minute key"));
    let seats: Vec<String> = fam.weights.iter().map(|(s, _)| s.clone()).collect();
    let got = minute_lanes(keyed, &seats, num(s, "planpace.headroom_cut_share", 0.85));
    let Some(n) = got["lanes"].as_i64() else {
        let why = got["why"].as_str().unwrap_or_default();
        entry.insert("retry".into(), json!(why.starts_with("missing: measured tokens") || why.starts_with("missing: the per-minute key")));
        entry.insert("why".into(), json!(why));
        return entry;
    };
    let (floor, ceiling) = floor_ceiling(fam, s);
    // No floor under a key whose measured peak minute already reaches the fill line: one more lane is more 429s.
    let at_limit = got["at_limit"] == true;
    let lanes = if at_limit { n.min(ceiling) } else { n.min(ceiling).max(floor) };
    let age = got["at"].as_f64().map_or_else(|| "UNKNOWN".to_owned(), |at| format!("{}m", ((now - at) as i64).max(0) / 60));
    let basis = format!("{}{}{}; reading {age} old", got["basis"].as_str().unwrap_or_default(),
                        if at_limit && lanes == 0 { "; at its limit: no floor" } else { "" },
                        if lanes == n { String::new() } else { format!("; clamped to {lanes} (floor {floor}, ceiling {ceiling})") });
    for (k, v) in [("lanes", json!(lanes)), ("state", json!("derived")), ("derived_at", json!(now)), ("why", Value::Null),
                   ("retry", json!(false)), ("basis", json!(basis))] {
        entry.insert(k.into(), v);
    }
    entry
}

fn binding(by_key: Option<Map<String, Value>>, by_pool: Option<Map<String, Value>>) -> Map<String, Value> {
    let (mut key, pool) = match (by_key, by_pool) {
        (Some(k), Some(p)) => (k, p),
        (k, p) => return k.or(p).unwrap_or_default(),
    };
    let derived = |e: &Map<String, Value>| e.get("state") == Some(&json!("derived"));
    let said = |e: &Map<String, Value>, k: &str| e.get(k).and_then(Value::as_str).unwrap_or("None").to_owned();
    match (derived(&key), derived(&pool)) {
        (true, true) => {
            let lanes = |e: &Map<String, Value>| e.get("lanes").and_then(Value::as_i64).unwrap_or(0);
            let (mut win, other) = if lanes(&pool) < lanes(&key) { (pool, key) } else { (key, pool) };
            let basis = format!("{}; binds over {} {} ({})", said(&win, "basis"), said(&other, "pool"), lanes(&other), said(&other, "basis"));
            win.insert("basis".into(), json!(basis));
            win
        }
        (k, p) if k || p => {
            let (mut win, other) = if k { (key, pool) } else { (pool, key) };
            let pool_word = other.get("pool").and_then(Value::as_str).unwrap_or("the other meter").to_owned();
            let basis = format!("{}; {pool_word} UNKNOWN ({})", said(&win, "basis"), said(&other, "why"));
            win.insert("basis".into(), json!(basis));
            win
        }
        _ => {
            let why = format!("{}; pool {}: {}", said(&key, "why"), said(&pool, "pool"), said(&pool, "why"));
            let retry = key.get("retry") == Some(&json!(true)) || pool.get("retry") == Some(&json!(true));
            key.insert("why".into(), json!(why));
            key.insert("retry".into(), json!(retry));
            key
        }
    }
}

pub type MinuteReader<'a> = &'a dyn Fn(&[String]) -> Option<Value>;

pub fn derive(fams: &BTreeMap<String, Fam>, rows: &BTreeMap<String, Mode>, seat_family: &dyn Fn(&str) -> Option<String>,
              prev: &Map<String, Value>, now: f64, s: &Settings, minute: Option<MinuteReader<'_>>)
              -> BTreeMap<String, Map<String, Value>> {
    let mut out = BTreeMap::new();
    for (family, fam) in fams.iter().filter(|(_, f)| f.state == State::Active) {
        let last = prev.get(family).and_then(Value::as_object).cloned().unwrap_or_default();
        let mut entry = Map::new();
        for (k, v) in [("at", json!(now)), ("lanes", last.get("lanes").cloned().unwrap_or(Value::Null)),
                       ("derived_at", last.get("derived_at").cloned().unwrap_or(Value::Null)),
                       ("measured", last.get("measured").cloned().unwrap_or(Value::Null)), ("state", json!("UNKNOWN")),
                       ("why", Value::Null), ("basis", last.get("basis").cloned().unwrap_or(Value::Null)), ("retry", json!(true))] {
            entry.insert(k.into(), v);
        }
        let seats: Vec<String> = fam.weights.iter().map(|(s, _)| s.clone()).collect();
        // A family may draw on a per-minute key AND a window pool (Morph's key and its daily allowance): it carries the smaller.
        let keyed = minute.and_then(|m| m(&seats));
        let by_key = keyed.as_ref().map(|k| key_lanes(fam, entry.clone(), k, now, s));
        let by_pool = match pool_row(fam, rows, seat_family, s, keyed.is_none()) {
            Ok((pool, row)) => Ok(pool_lanes(fam, entry.clone(), &pool, row, now, s)),
            Err(why) => Err(why),
        };
        let got = match (by_key, by_pool) {
            (None, Err(why)) => {
                entry.insert("retry".into(), json!(why.starts_with("no pool meter reads")));
                entry.insert("why".into(), json!(why));
                entry
            }
            (key, pool) => binding(key, pool.ok()),
        };
        out.insert(family.clone(), got);
    }
    for (family, entry) in out.iter_mut() {
        let Some((n, said)) = plan_lanes(family, s) else { continue };
        if entry.get("state").and_then(Value::as_str) == Some("derived") {
            if entry.get("lanes").and_then(Value::as_u64).is_some_and(|l| l > n) {
                let basis = format!("{}; capped at the plan constant {said}", entry.get("basis").and_then(Value::as_str).unwrap_or("None"));
                entry.insert("lanes".into(), json!(n));
                entry.insert("basis".into(), json!(basis));
            }
            continue;
        }
        let basis = format!("{said}; measured input {}", entry.get("why").and_then(Value::as_str).unwrap_or("none"));
        for (k, v) in [("lanes", json!(n)), ("state", json!("plan")), ("derived_at", json!(now)), ("retry", json!(false)), ("why", Value::Null), ("basis", json!(basis))] {
            entry.insert(k.into(), v);
        }
    }
    out
}

/// `<state root>/.state/family-lanes-derived.json`.
pub fn derived_path(root: &Path) -> PathBuf {
    root.join(".state").join(DERIVED)
}

pub fn derivation_on(s: &Settings) -> bool {
    num(s, "subagent_cap.family_lanes_derive_s", 3600.0) > 0.0
}

pub fn derived_record(root: &Path) -> Map<String, Value> {
    fleetd_infra::fs::read_regular(&derived_path(root)).ok().and_then(|raw| fleetd_infra::json::decode(&raw).ok()).unwrap_or_default()
}

/// Every standing budget as the door enforces it: members, the seats read idle, the derivation applied, and who gets the lanes.
pub fn fams(inputs: &Inputs, derived: &Map<String, Value>) -> BTreeMap<String, Fam> {
    let entries = derived.get("families").and_then(Value::as_object);
    let mut out: BTreeMap<String, Fam> = inputs.budgets.iter().map(|(family, b)| (family.clone(), Fam::new(b, inputs.members(b)))).collect();
    let on = inputs.settings.as_ref().is_ok_and(|s| s.get(ACTIVE_KEY) != Value::Bool(false));
    let live = |f: &Fam| f.state == State::Active && f.budget.is_some();
    if let (true, Some(read)) = (on, &inputs.activity) {
        let mut seats: Vec<String> = out.values().filter(|f| live(f)).flat_map(|f| f.weights.iter().filter(|(_, w)| *w > 0).map(|(s, _)| s.clone())).collect();
        seats.sort();
        seats.dedup();
        if !seats.is_empty() {
            let got = read(&seats, inputs.clock.now);
            out.values_mut().filter(|f| live(f)).for_each(|f| f.read_idle(&got));
        }
    }
    for (family, fam) in out.iter_mut() {
        apply_derived(fam, entries.and_then(|e| e.get(family)).and_then(Value::as_object));
    }
    out
}

pub fn derive_pass(root: &Path, inputs: &Inputs, rows: &BTreeMap<String, Mode>, top: Option<&Top>, minute: Option<&Minute>, now: f64,
                   s: &Settings) -> Result<Option<Value>, String> {
    if !derivation_on(s) {
        return Ok(None);
    }
    let every = num(s, "subagent_cap.family_lanes_derive_s", 3600.0);
    let prev = derived_record(root);
    let at = prev.get("at").and_then(Value::as_f64);
    let before = prev.get("families").and_then(Value::as_object).cloned().unwrap_or_default();
    let hourly = at.is_none_or(|at| !(0.0..every).contains(&(now - at)));
    let limit = num(s, "subagent_cap.family_lanes_unread_retries", 3.0) as u64;
    let retry: Vec<String> = before.iter().filter(|(_, e)| {
        e["state"] == "UNKNOWN" && e["retry"] == true && e["tries"].as_u64().unwrap_or(0) < limit
    }).map(|(f, _)| f.clone()).collect();
    if !hourly && retry.is_empty() {
        return Ok(None);
    }
    let mut recs = fams(inputs, &Map::new());
    if !hourly {
        recs.retain(|f, _| retry.contains(f));
    }
    let seat_family = |seat: &str| inputs.family_of(seat).ok();
    let keyed = minute.map(|m| move |seats: &[String]| m(seats, now));
    let mut fresh = derive(&recs, rows, &seat_family, &before, now, s, keyed.as_ref().map(|k| k as &dyn Fn(&[String]) -> Option<Value>));
    for (family, entry) in fresh.iter_mut() {
        let seats: Vec<String> = recs[family].weights.iter().map(|(s, _)| s.clone()).collect();
        let held = top.map_or_else(|| json!({"seat": null, "why": "no work-graph rank reader is bound"}), |t| t(&seats));
        entry.insert("top".into(), held);
        let tries = if entry["state"] == "UNKNOWN" && entry["retry"] == true {
            if hourly { 1 } else { before.get(family).and_then(|e| e["tries"].as_u64()).unwrap_or(0).saturating_add(1u64) }
        } else {
            0
        };
        entry.insert("tries".into(), json!(tries));
    }
    let mut families: Map<String, Value> = if hourly { Map::new() } else { before };
    families.extend(fresh.into_iter().map(|(f, e)| (f, Value::Object(e))));
    let mut doc = json!({"v": 1, "at": if hourly { json!(now) } else { json!(at) }, "every_s": every as i64, "families": families});
    if !hourly {
        doc["retried_at"] = json!(now);
        doc["retried"] = json!(retry);
    }
    let bytes = fleetd_infra::json::encode(&doc).map_err(|e| e.to_string())?;
    let path = derived_path(root);
    path.parent().map_or(Ok(()), fleetd_infra::fs::create_private_dirs).map_err(|e| format!("{}: {e}", path.display()))?;
    fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(doc))
}

fn safe_duration(secs: f64, min: f64, max: f64, fallback: f64) -> Duration {
    let clamped = if secs.is_finite() { secs.clamp(min, max) } else { fallback };
    fleetd_infra::time::safe_duration_secs(clamped)
}

pub struct Rest {
    root: PathBuf,
    door: Arc<dyn RestDoor>,
}

impl Rest {
    pub(crate) fn new(root: &Path, door: Arc<dyn RestDoor>) -> Rest {
        Rest { root: root.to_path_buf(), door }
    }

    fn rested(&self) -> Result<BTreeMap<String, Value>, String> {
        let path = self.root.join(".state").join(RECORD);
        let raw = match fleetd_infra::fs::read_regular(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(format!("{RECORD} unreadable ({e})")),
        };
        let doc: Value = fleetd_infra::json::decode(&raw).map_err(|e| format!("{RECORD} unreadable ({e})"))?;
        let seats = doc.get("seats").and_then(Value::as_object).ok_or_else(|| format!("{RECORD} is not a family-rest record"))?;
        Ok(seats.iter().filter(|(_, e)| e.is_object()).map(|(s, e)| (s.clone(), e.clone())).collect())
    }

    /// One pass at `now`: (steps taken, whys said).
    fn tick(&self, s: &Settings, now: f64) -> Result<(usize, Vec<String>), String> {
        let inputs = Inputs::load(&self.root, now);
        let fams = inputs.fams();
        let mut rested = self.rested().map_err(|e| format!("family rest did not read: {e}"))?;
        // A seat whose process did not read when its rest ended (`wake`) is out of the plan, and asked again after its steps.
        let waiting: Vec<(String, Value)> = rested.iter().filter(|(_, e)| e.get("wake").is_some()).map(|(s, e)| (s.clone(), e.clone())).collect();
        rested.retain(|_, e| e.get("wake").is_none());
        let current = |seat: &str| match fleetd_seats::lifecycle::read_rest(&self.root, seat) {
            fleetd_seats::lifecycle::RestReading::Read(rec) => Ok(rec.map(|r| Held {
                over: fleetd_seats::wake::rest::over(&r, now), by: Some(r.by), because: Some(r.because),
            })),
            fleetd_seats::lifecycle::RestReading::Unreadable(why) => Err(why),
        };
        let busy = |seat: &str| self.door.busy(seat);
        let steps = rest_plan(&fams, &rested, &current, &busy);
        let mut whys = Vec::new();
        let mut done = 0;
        for (step, seat, family, why) in &steps {
            match step {
                Step::Defer => {}
                Step::Forget => {
                    rested.remove(seat);
                }
                Step::Adopt => {
                    rested.insert(seat.clone(), json!({"family": family, "at": now}));
                }
                Step::Rest => match self.door.rest(seat, why) {
                    Ok(()) => {
                        rested.insert(seat.clone(), json!({"family": family, "at": now}));
                        done += 1;
                    }
                    Err(e) => whys.push(format!("{seat} not rested: {e}")),
                },
                Step::End => match self.door.end(seat, why) {
                    Ok(()) => {
                        rested.remove(seat);
                        done += 1;
                        let after = self.door.after_rest(seat);
                        whys.extend(after.left_down().map(|e| format!("{seat} {e}")));
                        if after.unread() {
                            rested.insert(seat.clone(), json!({"family": family, "at": now, "wake": true}));
                        }
                    }
                    Err(e) => whys.push(format!("{seat}'s rest not ended: {e}")),
                },
            }
        }
        // One the plan wants at rest, now or once it is idle, waits as it is.
        let stays = |seat: &str| steps.iter().any(|(step, name, _, _)| name == seat && matches!(step, Step::Rest | Step::Defer));
        for (seat, entry) in waiting {
            if rested.contains_key(&seat) { continue; }
            if stays(&seat) {
                rested.insert(seat, entry);
                continue;
            }
            let after = self.door.after_rest(&seat);
            whys.extend(after.left_down().map(|e| format!("{seat} {e}")));
            if after.unread() { rested.insert(seat, entry); }
        }
        let wait = safe_duration(num(s, "planner.settings_lock_wait_s", 5.0), 0.0, 3600.0, 5.0);
        if let Err(e) = fleetd_bones::lane_passes::save_family_rest(&self.root.join(".state"), &rested, wait) {
            whys.push(format!("record not written ({e})"));
        }
        Ok((done, whys))
    }
}

impl Body for Rest {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(why) => return Outcome::Failed(why),
        };
        ctx.wake_in(safe_duration(num(&s, "bones.family_rest.look_s", 120.0), 10.0, 86_400.0, 120.0));
        if !s.flag("bones.family_rest.enabled") {
            return Outcome::Unchanged;
        }
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        match self.tick(&s, now) {
            Err(why) => Outcome::Failed(why),
            Ok((_, whys)) if !whys.is_empty() => Outcome::Failed(whys.join("; ")),
            Ok((0, _)) => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    /// A test's door: the seat domain is not there, so every arm says so.
    struct NoSeats;
    impl RestDoor for NoSeats {
        fn rest(&self, _: &str, _: &str) -> Result<(), String> { Err("no seat domain in this test".into()) }
        fn end(&self, _: &str, _: &str) -> Result<(), String> { Err("no seat domain in this test".into()) }
        fn busy(&self, _: &str) -> Option<String> { Some("no seat domain in this test".into()) }
        fn after_rest(&self, _: &str) -> fleetd_seats::duty::AfterRest { fleetd_seats::duty::AfterRest::Left("no seat domain in this test".into()) }
    }

    #[test]
    fn rest_tick_does_not_panic_on_negative_or_huge_lock_wait() {
        let dir = std::env::temp_dir().join(format!("g5-w3-fam-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        for bad in [-1.0, 1e30] {
            let mut doc = Map::new();
            doc.insert("planner.settings_lock_wait_s".into(), json!(bad));
            let s = Settings::from_doc(doc);
            let rest = Rest::new(&dir, Arc::new(NoSeats));
            let res = rest.tick(&s, 1_700_000_000.0);
            assert!(res.is_ok(), "Rest::tick must not panic for wait={bad}: {res:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A door whose rests do not write, over seats that read idle or not; it notes each seat asked to go on.
    struct Refusing { busy: bool, asked: std::sync::Mutex<Vec<String>> }
    impl RestDoor for Refusing {
        fn rest(&self, _: &str, _: &str) -> Result<(), String> { Err("the disk is full".into()) }
        fn end(&self, _: &str, _: &str) -> Result<(), String> { Ok(()) }
        fn busy(&self, _: &str) -> Option<String> { self.busy.then(|| "its turn does not read".into()) }
        fn after_rest(&self, seat: &str) -> fleetd_seats::duty::AfterRest {
            self.asked.lock().unwrap().push(seat.into());
            fleetd_seats::duty::AfterRest::Started
        }
    }

    // danger: lost-data: a seat its family has no lane for is started because its rest did not write
    #[test]
    fn a_seat_the_plan_wants_at_rest_is_not_started_by_the_second_look() {
        let dir = std::env::temp_dir().join(format!("g5-fam-second-look-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in [".state", "seats", "chat"] { std::fs::create_dir_all(dir.join(sub)).unwrap(); }
        let put = |name: &str, doc: Value| std::fs::write(dir.join(name), doc.to_string()).unwrap();
        put(crate::settings::OVERRIDES, json!({"subagent_cap.family_lanes": ["flash=6:split=a/2+b/2+c/2"]}));
        put("chat/.roster.json", json!({"a": {}, "b": {}, "c": {}}));
        for seat in ["a", "b", "c"] { put(&format!("seats/{seat}.json"), json!({"v": 1, "seat": seat, "harness": "vendor-cli", "family": "flash"})); }
        let now = 1_800_000_000.0;
        // The family is tight, so `a` is to rest; or it has room. `a` waits to be read since its last rest ended.
        for (lanes, tight, busy) in [(3, true, false), (3, true, true), (6, false, false)] {
            put(".state/family-lanes-derived.json", json!({"v": 1, "at": now, "every_s": 3600, "families": {"flash": {"lanes": lanes, "state": "derived",
                "top": {"seat": "b", "row": "task/1"}, "pace_read": {"burn_pct_h": 2.0, "allowed": 1.0, "tight": tight}}}}));
            put(".state/family-rest.json", json!({"v": 1, "seats": {"a": {"family": "flash", "at": 1.0, "wake": true}}}));
            let door = Arc::new(Refusing { busy, asked: std::sync::Mutex::default() });
            let rest = Rest::new(&dir, door.clone());
            let (_, whys) = rest.tick(&Settings::load(&dir).unwrap(), now).unwrap();
            let asked = door.asked.lock().unwrap().clone();
            assert_eq!(whys.iter().any(|w| w.starts_with("a not rested")), tight && !busy, "{whys:?}");
            assert_eq!(asked, if tight { vec![] } else { vec!["a".to_owned()] }, "lanes={lanes} busy={busy}: {whys:?}");
            assert_eq!(rest.rested().unwrap().get("a").is_some_and(|e| e["wake"] == true), tight, "it waits as it was, or is done");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rest_run_does_not_panic_on_huge_look_s() {
        struct Probe {
            rest: Rest,
            tx: std::sync::mpsc::Sender<bool>,
        }
        impl Body for Probe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.rest.run(ctx)
                }));
                let ok = res.is_ok();
                let _ = self.tx.send(ok);
                res.unwrap_or_else(|_| Outcome::Failed("panicked".into()))
            }
        }

        let dir = std::env::temp_dir().join(format!("g5-w3-fam-look-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({"bones.family_rest.enabled": false, "bones.family_rest.look_s": 1e30});
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        let bones = fleetd_bones::Bones::start(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let rest = Rest::new(&dir, Arc::new(NoSeats));
        bones
            .mount(
                PASS_ID,
                fleetd_bones::clock::Mount {
                    inputs: vec![],
                    due_in: Some(Duration::ZERO),
                    at_start: false,
                    doc: "hardening w3 familylanes probe".into(),
                    body: Box::new(Probe { rest, tx }),
                },
            )
            .unwrap();
        let ok = rx.recv_timeout(Duration::from_secs(10)).expect("probe ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "familylanes Rest::run must not panic on huge look_s");
    }
}
