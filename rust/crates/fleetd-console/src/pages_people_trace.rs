//! HTML renderers for `/seats` (the unified Tuftian Agents page replacing `/roster`, `/team`, `/seats`),
//! `/health` operational sections (Readiness, Orca version, Notary, Claims), `/trace`, plus the shared
//! `"read X ago"` `<h1>` helper. Renders strictly from `PageData` with full HTML escaping, zero direct
//! filesystem reads, zero JS bloat, and owner-gated actions.

use crate::backing::PageData;
use crate::decisions::free_text;
use crate::pages_b2::qenc;
use crate::render::{ago_words, esc};
use crate::roster::epoch_secs;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const STALE_TURN_S: u64 = 3600;
const NO_PROJECT: &str = "no project";
const DEFAULT_SINCE: &str = "1h";
const TRACE_WINDOWS: &[&str] = &["15m", "1h", "6h", "24h"];
const TRACE_CATEGORIES: &[&str] = &["request", "tool", "turn", "chat", "hook", "queue", "bones", "edge", "context"];
const TRACE_PAGE_SIZE: usize = 50;

const CAPABILITIES: &[(&str, &str)] = &[
    ("beacon", "beacon liveness"), ("health", "seat health"), ("hooks", "hooks answering"),
    ("hookpaths", "hook programs"), ("rules", "rules injected"), ("skills", "skills"),
    ("mcps", "MCPs"), ("lanes", "lanes"), ("mood", "mood"),
];

/// The eleven aligned dots shown on every agent line, in fixed order matching `seat_card::TRAITS`,
/// with `carry` labeled "Memory carry" (replacing dead autofold).
const ELEVEN_DOTS: &[(&str, &str, &str)] = &[
    ("hooks", "Hk", "hooks"),
    ("rules", "Ru", "rules"),
    ("skills", "Sk", "skills"),
    ("mcps", "Mp", "MCPs"),
    ("carry", "Ca", "Memory carry"),
    ("project", "Pr", "project"),
    ("face", "Fc", "face"),
    ("name", "Nm", "name"),
    ("cred_home", "Cr", "cred home"),
    ("waiter", "Wt", "waiter"),
    ("harness", "Hr", "harness"),
];

const SEAT_TONES: &[(&str, &str)] = &[
    ("Working", "ok"), ("Listening", "ok"), ("Paused", ""), ("Unattended", "warn"), ("Asleep", ""),
    ("Unknown", "warn"), ("Gone", "warn"), ("Cut off", "bad"), ("Crashed", "bad"), ("Archived", ""), ("Retired", ""), ("Parked", ""),
];

const SPARK_BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Read age in seconds from `data.facts` (`age_s` or `read_at`), defaulting to `0` for a fresh read.
pub(crate) fn page_age_s(data: &PageData) -> u64 {
    let from_obj = |obj: &Map<String, Value>| -> Option<u64> {
        obj.get("age_s").and_then(as_u64).or_else(|| obj.get("read_at").and_then(epoch_secs).map(|t| age_since(now_unix_s(), t)))
    };
    from_obj(&data.facts)
        .or_else(|| data.facts.get("document").and_then(Value::as_object).and_then(from_obj))
        .unwrap_or(0)
}

/// Shared `"read X ago"` `<h1>` heading helper for console pages.
pub(crate) fn h1_with_age(title: &str, subtitle_html: &str, age_s: u64) -> String {
    let age = format!("read {} ago", ago_words(age_s));
    if subtitle_html.is_empty() { format!("<h1>{} <small>{age}</small></h1>", esc(title)) }
    else { format!("<h1>{} <small>{subtitle_html}; {age}</small></h1>", esc(title)) }
}

/// Dispatch entry for `roster`, `team`, `seats`, and `trace`.
pub(crate) fn draw(page_key: &str, data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    if matches!(page_key, "seats" | "roster" | "team") {
        let zone = fleetd_infra::time::Zone::local();
        return draw_seats_page(data, door, false, query, &zone);
    }
    let title = match page_key { "trace" => "Trace", _ => page_key };
    let age_s = page_age_s(data);
    let mut out = format!(r#"<section class="panel" data-view="{}">"#, esc(page_key));
    if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
        let _ = write!(out, r#"<h1>{} <small>read {} ago</small> <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}</p></section>"#, esc(title), ago_words(age_s), esc(why));
        return out;
    }
    if page_key == "trace" {
        draw_trace(data, query, age_s, &mut out);
    }
    out.push_str("</section>");
    out
}

/// Render the unified Tuftian Agents page at `/seats` (with `can_dm` gated on `console.write_routes` + signed-in owner).
pub(crate) fn draw_seats_page(
    data: &PageData,
    door: Option<&str>,
    can_dm: bool,
    query: &Map<String, Value>,
    zone: &fleetd_infra::time::Zone,
) -> String {
    let age_s = page_age_s(data);
    let mut out = String::from(r#"<section class="panel" data-view="seats">"#);
    if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
        let _ = write!(out, r#"<h1>Agents <small>read {} ago</small> <span class="pill warn">not read</span></h1><p class="notice warn">{}</p></section>"#, ago_words(age_s), esc(why));
        return out;
    }
    draw_agents(data, door, can_dm, query, zone, age_s, &mut out);
    out.push_str("</section>");
    out
}

pub(crate) fn norm_dot(s: &str) -> &'static str {
    match s { "ok" => "ok", "warn" => "warn", "bad" => "bad", _ => "unknown" }
}

pub(crate) fn verdict_dot(v: &str) -> &'static str {
    match v.trim().to_ascii_lowercase().as_str() {
        "covered" | "trusted" | "ok" | "healthy" | "folded" | "under" | "done" | "n/a" | "green" | "delivered" => "ok",
        "partial" | "waking" | "busy" | "cooling" | "waiting" | "full" | "resting" | "yellow" | "amber" | "degraded" => "warn",
        "deaf" | "deaf_in_effect" | "deaf-in-effect" | "disagree" | "over" | "refused" | "firing" | "walled" | "red" | "missed" => "bad",
        _ => "unknown",
    }
}

fn dot_glyph(d: &str) -> &'static str {
    match d { "ok" => "●", "warn" => "◐", "bad" => "●", _ => "·" }
}
fn dot_order(d: &str) -> u8 {
    match d { "bad" => 0, "warn" => 1, "unknown" => 2, _ => 3 }
}
fn owes_no_reading(st: &str) -> bool {
    st_in(st, &["asleep", "saved only", "crashed", "gone", "retired", "archived", "parked", "paused", "unattended"])
}
fn seat_order(st: &str) -> usize {
    SEAT_TONES.iter().position(|&(k, _)| k.eq_ignore_ascii_case(st)).unwrap_or(SEAT_TONES.len())
}
fn is_down_intent(st: &str) -> bool { st_in(st, &["paused", "unattended", "asleep", "retired", "parked", "archived"]) }
fn is_inactive(st: &str) -> bool { st_in(st, &["asleep", "paused", "parked", "unattended", "saved only", "retired", "archived", "gone"]) }
fn is_trouble(st: &str) -> bool { st_in(st, &["unknown", "gone", "cut off", "crashed"]) }
fn is_proven_down(st: &str) -> bool { st_in(st, &["cut off", "crashed"]) }

fn local_clock(secs: i64, zone: &fleetd_infra::time::Zone) -> String {
    UtcTimestamp::from_unix_parts(secs, 0)
        .map_or_else(|| "unknown".into(), |ts| crate::render::local_clock_12h(ts, zone))
}

fn local_time_html(secs: i64, zone: &fleetd_infra::time::Zone) -> String {
    UtcTimestamp::from_unix_parts(secs, 0)
        .map_or_else(|| "unknown".into(), |ts| crate::render::local_time_tag(ts, zone))
}

fn unanswered_count_phrase(n: u64) -> String {
    match n {
        0 => "hooks unanswered".into(),
        1 => "1 hook call unanswered".into(),
        _ => format!("{n} hook calls unanswered"),
    }
}

fn runtime_hooks_phrase(reading: &str) -> String {
    let trimmed = reading.trim();
    if let Some(n) = trimmed.split_whitespace().next().and_then(|w| w.parse::<u64>().ok()) {
        if trimmed.contains("unanswered") {
            return unanswered_count_phrase(n);
        }
    }
    "hooks unanswered".into()
}

enum UnansweredHooks {
    Recent(u64),
    Older { count: u64, age_s: u64 },
}

fn raw_hooks_cap(r: &Value) -> Option<&Map<String, Value>> {
    r.get("dots")
        .and_then(|d| {
            d.get("hooks").or_else(|| {
                d.as_array()
                    .and_then(|a| a.iter().find(|e| e.get("key").and_then(Value::as_str) == Some("hooks")))
            })
        })
        .or_else(|| r.get("capabilities").and_then(|c| c.get("hooks")))
        .and_then(Value::as_object)
}

fn extract_unanswered_hooks(r: &Value, hooks_cap: Option<&DotReading>) -> Option<UnansweredHooks> {
    if let Some(o) = raw_hooks_cap(r) {
        if let (Some(rec), Some(tot)) = (
            o.get("unanswered_recent").and_then(as_u64),
            o.get("unanswered_total").and_then(as_u64),
        ) {
            if rec > 0 {
                return Some(UnansweredHooks::Recent(rec));
            }
            if tot > 0 {
                let age_s = o
                    .get("unanswered_age_s")
                    .and_then(as_u64)
                    .or_else(|| o.get("age_s").and_then(as_u64))
                    .unwrap_or(STALE_TURN_S);
                return Some(UnansweredHooks::Older { count: tot, age_s });
            }
            return None;
        }
        let v = o.get("verdict").and_then(Value::as_str).unwrap_or("");
        let d = o.get("dot").and_then(Value::as_str).map(norm_dot).unwrap_or_else(|| verdict_dot(v));
        let rd = opt_str(o, "reading").unwrap_or("");
        if d == "bad" && rd.contains("unanswered") {
            let n = rd.split_whitespace().next().and_then(|w| w.parse::<u64>().ok()).unwrap_or(0);
            if let Some(age_s) = o.get("age_s").and_then(as_u64).filter(|&a| a >= STALE_TURN_S) {
                return Some(UnansweredHooks::Older { count: n, age_s });
            }
            return Some(UnansweredHooks::Recent(n));
        }
    }
    if let Some(c) = hooks_cap.filter(|c| c.dot == "bad" && c.reading.contains("unanswered")) {
        let n = c.reading.split_whitespace().next().and_then(|w| w.parse::<u64>().ok()).unwrap_or(0);
        if let Some(age_s) = c.age_s.filter(|&a| a >= STALE_TURN_S) {
            return Some(UnansweredHooks::Older { count: n, age_s });
        }
        return Some(UnansweredHooks::Recent(n));
    }
    None
}

fn static_hooks_phrase(reading: &str) -> &'static str {
    let low = reading.to_ascii_lowercase();
    if low.contains("missing") || low.contains("no hooks") || low.contains("disabled") {
        "hooks missing"
    } else {
        "hooks config drift"
    }
}

fn needs_attention(r: &AgentRow<'_>) -> bool {
    if is_proven_down(&r.state) {
        return true;
    }
    if is_inactive(&r.state) {
        return false;
    }
    r.problem.as_ref().is_some_and(|(t, _)| *t == "bad")
        || r.code_cls == "bad"
        || r.eleven.iter().any(|d| d.dot == "bad" && matches!(d.key, "hooks" | "rules" | "skills" | "mcps" | "carry" | "cred" | "waiter"))
        || r.caps.iter().any(|d| d.dot == "bad" && matches!(d.key, "beacon" | "health" | "hooks"))
}
fn is_left_out(st: &str) -> bool { st_in(st, &["archived", "gone", "retired"]) }

struct DotReading {
    key: &'static str,
    label: &'static str,
    dot: &'static str,
    reading: String,
    age_s: Option<u64>,
}

struct TeamAgent { label: String, kind: String, age_s: u64, workflow: String }

struct AgentRow<'a> {
    raw: &'a Value,
    seat: String,
    face: String,
    state: String,
    reason: String,
    role: String,
    provider: String,
    family: String,
    model: String,
    program: String,
    window: String,
    project: String,
    cred_home: String,
    folder: String,
    baseload: bool,
    held: bool,
    eleven: Vec<DotReading>,
    caps: Vec<DotReading>,
    last_str: String,
    last_stale: bool,
    last_why: String,
    can: String,
    can_text: String,
    can_end: Option<i64>,
    code_cls: &'static str,
    code_word: String,
    code_why: String,
    running: Option<u64>,
    cap: Option<u64>,
    kids: Option<u64>,
    agents_why: Option<String>,
    ordinary: Vec<TeamAgent>,
    swarms: BTreeMap<String, Vec<TeamAgent>>,
    spark: String,
    problem: Option<(&'static str, String)>,
    worst: u8,
}

fn extract_cap_dot(r: &Value, key: &'static str, label: &'static str) -> DotReading {
    let raw = r.get("dots").and_then(|d| {
        d.get(key).or_else(|| d.as_array().and_then(|a| a.iter().find(|e| e.get("key").and_then(Value::as_str) == Some(key))))
    }).or_else(|| r.get("capabilities").and_then(|c| c.get(key)));
    match raw {
        Some(Value::String(s)) => DotReading { key, label, dot: verdict_dot(s), reading: s.clone(), age_s: None },
        Some(Value::Object(o)) => {
            let v = o.get("verdict").and_then(Value::as_str).unwrap_or("");
            let mut d = o.get("dot").and_then(Value::as_str).map(norm_dot).unwrap_or_else(|| verdict_dot(v));
            let rd = opt_str(o, "reading").unwrap_or(if v.is_empty() { "not read" } else { v });
            let age_s = o.get("age_s").and_then(as_u64);
            // Older (>= 1h) unanswered hook history is shown grey with age, never as a red fault now.
            if key == "hooks"
                && d == "bad"
                && rd.contains("unanswered")
                && o.get("unanswered_recent").and_then(as_u64).unwrap_or(0) == 0
                && age_s.is_some_and(|a| a >= STALE_TURN_S)
            {
                d = "unknown";
            }
            DotReading { key, label, dot: d, reading: rd.to_owned(), age_s }
        }
        _ => DotReading { key, label, dot: "unknown", reading: "not read".into(), age_s: None },
    }
}

fn extract_trait_dot(r: &Value, key: &'static str, label: &'static str, caps: &[DotReading]) -> DotReading {
    if let Some(t) = r.get("traits").and_then(|t| t.get(key)).and_then(Value::as_object) {
        let color = t.get("color").and_then(Value::as_str).unwrap_or("unknown");
        let dot = verdict_dot(color);
        let detail = opt_str(t, "detail").unwrap_or("not read").to_owned();
        let age_s = t.get("age_s").and_then(as_u64);
        // Merge with capability dot of same key only if the capability dot is a real worse failure (never let "unknown" overwrite a real trait verdict).
        if let Some(c) = caps.iter().find(|c| c.key == key) {
            if matches!(c.dot, "bad" | "warn") && dot_order(c.dot) < dot_order(dot) {
                return DotReading { key, label, dot: c.dot, reading: c.reading.clone(), age_s: c.age_s.or(age_s) };
            }
            return DotReading { key, label, dot, reading: detail, age_s: age_s.or(c.age_s) };
        }
        return DotReading { key, label, dot, reading: detail, age_s };
    }
    if let Some(c) = caps.iter().find(|c| c.key == key) {
        return DotReading { key, label, dot: c.dot, reading: c.reading.clone(), age_s: c.age_s };
    }
    DotReading { key, label, dot: "unknown", reading: "not read".into(), age_s: None }
}

fn parse_agent(v: &Value) -> TeamAgent {
    let task = pick(v, &["task", "title", "id"]);
    let kind = pick(v, &["kind"]);
    TeamAgent {
        label: if task.is_empty() { "agent".into() } else { task },
        kind: if kind.is_empty() { "agent".into() } else { kind },
        age_s: v.get("age_s").and_then(as_u64).unwrap_or(0),
        workflow: pick(v, &["workflow"]),
    }
}

fn spark_from_record(r: &Value, last_age: Option<u64>) -> (String, String) {
    if let Some(arr) = r.get("activity_24h").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        let vals: Vec<u64> = arr.iter().map(|v| as_u64(v).unwrap_or(0)).collect();
        let max = vals.iter().copied().max().unwrap_or(0);
        let total: u64 = vals.iter().sum();
        if max == 0 {
            return ("............".into(), "24h activity: quiet".into());
        }
        let mut s = String::with_capacity(vals.len() * 3);
        for &v in &vals {
            if v == 0 {
                s.push('.');
            } else {
                let idx = ((v.saturating_mul(7)) / max).min(7) as usize;
                s.push(SPARK_BARS[idx]);
            }
        }
        return (s, format!("24h activity: {total} events (2h bins)"));
    }
    if let Some(a) = last_age.filter(|&a| a < 86_400) {
        let mut s = String::with_capacity(16);
        let bin = 11usize.saturating_sub((a / 7200) as usize).min(11);
        for i in 0..12 {
            s.push(if i == bin { '▄' } else { '.' });
        }
        return (s, format!("24h activity: last turn {} ago", ago_words(a)));
    }
    ("............".into(), "24h activity: not read".into())
}

fn parse_agent_row<'a>(data: &PageData, r: &'a Value, now_s: f64, zone: &fleetd_infra::time::Zone) -> AgentRow<'a> {
    let seat = pick(r, &["seat"]);
    let state = pick(r, &["state", "status"]);
    let reason = pick(r, &["reason", "why"]);
    let down = owes_no_reading(&state);

    let caps: Vec<DotReading> = CAPABILITIES.iter().map(|&(k, lab)| extract_cap_dot(r, k, lab)).collect();
    let eleven: Vec<DotReading> = ELEVEN_DOTS.iter().map(|&(k, _, lab)| extract_trait_dot(r, k, lab, &caps)).collect();

    let last_age = r.get("last_turn_age").and_then(as_u64)
        .or_else(|| r.get("age_s").and_then(as_u64))
        .or_else(|| r.get("updated").and_then(epoch_secs).map(|t| age_since(now_s, t)));
    let (last_raw, last_why) = (pick(r, &["last_turn"]), pick(r, &["last_turn_why"]));
    let last_str = if let Some(a) = last_age { format!("{} ago", ago_words(a)) }
        else if !last_raw.is_empty() { last_raw }
        else if down && last_why.is_empty() { state.to_ascii_lowercase() }
        else { "-".into() };
    let last_stale = r.get("last_turn_stale").and_then(Value::as_bool)
        .unwrap_or_else(|| last_age.is_some_and(|a| a > STALE_TURN_S) && !down);

    let (can, can_text, can_end) = match r.get("can_work") {
        Some(Value::Object(o)) => (
            o.get("verdict").and_then(Value::as_str).unwrap_or("unknown").to_owned(),
            o.get("text").and_then(Value::as_str).unwrap_or("").to_owned(),
            o.get("end").and_then(Value::as_i64),
        ),
        Some(Value::String(s)) if !s.is_empty() => (s.clone(), pick(r, &["can_work_text"]), r.get("can_work_end").and_then(Value::as_i64)),
        _ => ("unknown".into(), "hold state not read".into(), None),
    };
    let code_why = pick(r, &["code_mode_why"]);
    let (code_cls, code_word) = match r.get("code_mode") {
        Some(Value::Bool(true)) => ("ok", "on".into()),
        Some(Value::Bool(false)) => ("bad", "off".into()),
        Some(Value::String(s)) if s.eq_ignore_ascii_case("n/a") => ("ok", "n/a".into()),
        Some(Value::String(s)) if !s.is_empty() => ("", s.clone()),
        _ if down && code_why.is_empty() => ("", state.to_ascii_lowercase()),
        _ => ("", "not read".into()),
    };

    let mut agents_why = { let w = pick(r, &["agents_why", "children_why"]); (!w.is_empty()).then_some(w) };
    let (mut ordinary, mut swarms): (Vec<TeamAgent>, BTreeMap<String, Vec<TeamAgent>>) = (Vec::new(), BTreeMap::new());
    if let Some(arr) = r.get("agents").and_then(Value::as_array) {
        for a in arr {
            let p = parse_agent(a);
            if p.workflow.is_empty() { ordinary.push(p); } else { swarms.entry(p.workflow.clone()).or_default().push(p); }
        }
    }
    if let Some(arr) = r.get("swarms").and_then(Value::as_array) {
        for s in arr {
            let sid = pick(s, &["id"]);
            if sid.is_empty() { continue; }
            let e = swarms.entry(sid).or_default();
            if let Some(sa) = s.get("agents").and_then(Value::as_array) { e.extend(sa.iter().map(parse_agent)); }
        }
    }
    let has_child_arrays = r.get("agents").and_then(Value::as_array).is_some() || r.get("swarms").and_then(Value::as_array).is_some();
    if agents_why.is_none() && !has_child_arrays && r.get("children").is_none() && r.get("live_children").is_none() && r.get("running").is_none() {
        agents_why = None;
    }

    let family = pick(r, &["family"]);
    let model = pick(r, &["model", "upstream_model"]);
    let program = pick(r, &["program", "harness"]);
    let window = pick(r, &["window", "pane_host"]);
    let project = pick(r, &["project"]);
    let provider = pick(r, &["provider"]);
    let cred_home = pick(r, &["cred_home", "config_home"]).trim_end_matches('/').rsplit('/').next().unwrap_or("").to_owned();
    let folder = pick(r, &["worktree", "directory", "where"]);
    let held = reason.starts_with("RESTING (");
    let (spark, _) = spark_from_record(r, last_age);

    // 3-second problem phrase (colour ONLY for what needs the owner's action — sleeping/parked/paused are calm states!).
    let inactive = is_inactive(&state);
    let carry_dot = eleven.iter().find(|d| d.key == "carry");
    let hooks_dot = eleven.iter().find(|d| d.key == "hooks");
    let harness_dot = eleven.iter().find(|d| d.key == "harness");
    let hooks_cap = caps.iter().find(|d| d.key == "hooks");
    let unanswered_hooks = extract_unanswered_hooks(r, hooks_cap);
    let beacon_cap = caps.iter().find(|d| d.key == "beacon");
    let health_cap = caps.iter().find(|d| d.key == "health");
    let problem = if inactive {
        if matches!(can.as_str(), "walled" | "refused") {
            let until = can_end.map_or_else(String::new, |t| format!(" until {}", local_clock(t, zone)));
            Some(("warn", format!("walled{until}")))
        } else if can == "resting" || held {
            Some(("warn", "held".to_owned()))
        } else {
            None
        }
    } else if carry_dot.is_some_and(|d| d.dot == "bad") {
        let msg = carry_dot.map_or("memory carry missed", |d| {
            if d.reading.contains("opted out") { "carry opted out" }
            else if d.reading.contains("not opted in") { "carry not opted in" }
            else if d.reading.contains("missed") { "memory carry missed" }
            else { "memory carry broken" }
        });
        Some(("bad", msg.to_owned()))
    } else if matches!(can.as_str(), "walled" | "refused") {
        let until = can_end.map_or_else(String::new, |t| format!(" until {}", local_clock(t, zone)));
        Some(("bad", format!("walled{until}")))
    } else if let Some(UnansweredHooks::Recent(n)) = unanswered_hooks {
        Some(("bad", unanswered_count_phrase(n)))
    } else if hooks_cap.is_some_and(|d| d.dot == "bad") {
        Some(("bad", runtime_hooks_phrase(&hooks_cap.unwrap().reading)))
    } else if hooks_dot.is_some_and(|d| d.dot == "bad") {
        Some(("bad", static_hooks_phrase(&hooks_dot.unwrap().reading).to_owned()))
    } else if code_cls == "bad" {
        Some(("bad", "code mode off".to_owned()))
    } else if beacon_cap.is_some_and(|d| d.dot == "bad") {
        Some(("bad", "beacon deaf".to_owned()))
    } else if health_cap.is_some_and(|d| d.dot == "bad") {
        Some(("bad", "sensor firing".to_owned()))
    } else if is_proven_down(&state) {
        Some(("bad", clip(&reason, 48)))
    } else if carry_dot.is_some_and(|d| d.dot == "warn") {
        let msg = carry_dot.map_or("carry degraded", |d| {
            if d.reading.contains("opted out") { "carry opted out" } else { "carry degraded" }
        });
        Some(("warn", msg.to_owned()))
    } else if can == "resting" || held {
        Some(("warn", "held".to_owned()))
    } else if harness_dot.is_some_and(|d| d.dot == "bad") {
        Some(("warn", "harness behind".to_owned()))
    } else if let Some(UnansweredHooks::Older { count, age_s }) = unanswered_hooks {
        Some(("muted", format!("{} ({} ago)", unanswered_count_phrase(count), ago_words(age_s))))
    } else {
        None
    };

    let worst_eleven = eleven.iter().map(|d| dot_order(d.dot)).min().unwrap_or(3);
    let worst_caps = caps.iter().map(|d| dot_order(d.dot)).min().unwrap_or(3);
    let worst_prob = match problem { Some(("bad", _)) => 0, Some(("warn", _)) => 1, _ => 3 };
    let worst = worst_eleven.min(worst_caps).min(worst_prob);

    AgentRow {
        raw: r,
        face: seat_face(data, r, &seat),
        seat,
        state,
        reason,
        role: pick(r, &["role"]),
        provider,
        family,
        model,
        program,
        window,
        project,
        cred_home,
        folder,
        baseload: r.get("baseload").and_then(Value::as_bool).unwrap_or(false),
        held,
        eleven,
        caps,
        last_str,
        last_stale,
        last_why,
        can,
        can_text,
        can_end,
        code_cls,
        code_word,
        code_why,
        running: r.get("running").and_then(as_u64),
        cap: r.get("cap").and_then(as_u64),
        kids: r.get("children").or_else(|| r.get("live_children")).and_then(as_u64),
        agents_why,
        ordinary,
        swarms,
        spark,
        problem,
        worst,
    }
}

fn seats_href(group: &str, state: &str, project: &str, q: &str, all: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !group.is_empty() && group != "none" { parts.push(format!("group={}", qenc(group))); }
    if !state.is_empty() { parts.push(format!("state={}", qenc(state))); }
    if !project.is_empty() { parts.push(format!("project={}", qenc(project))); }
    if !q.is_empty() { parts.push(format!("q={}", qenc(q))); }
    if all { parts.push("all=1".to_owned()); }
    if parts.is_empty() { "/seats".to_owned() } else { format!("?{}", parts.join("&")) }
}

fn process_li(node: &Value, out: &mut String, depth: usize) {
    if depth > 16 { return; }
    let (cli, pid, sess) = (pick(node, &["cli"]), pick(node, &["pid"]), pick(node, &["session"]));
    let hl = if node.get("headless").and_then(Value::as_bool).unwrap_or(false) { " (headless helper)" } else { "" };
    let _ = write!(
        out,
        "<li>{} pid {} <small>{}{hl}</small>",
        esc(if cli.is_empty() { "agent" } else { &cli }),
        esc(&pid),
        esc(if sess.is_empty() { "session not read" } else { &sess }),
    );
    if let Some(kids) = node.get("children").and_then(Value::as_array).filter(|k| !k.is_empty()) {
        out.push_str("<ul>");
        for k in kids { process_li(k, out, depth + 1); }
        out.push_str("</ul>");
    }
    out.push_str("</li>");
}

fn draw_agents(
    data: &PageData,
    door: Option<&str>,
    can_dm: bool,
    query: &Map<String, Value>,
    zone: &fleetd_infra::time::Zone,
    age_s: u64,
    out: &mut String,
) {
    let now_s = now_unix_s();
    let all_rows: Vec<AgentRow<'_>> = rows_of(data, "records").iter().map(|r| parse_agent_row(data, r, now_s, zone)).collect();

    let mut state_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut project_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut left_out: Vec<&AgentRow<'_>> = Vec::new();
    let mut living_total = 0usize;
    for r in &all_rows {
        let st_key = if r.state.is_empty() { "Unknown".into() } else { r.state.clone() };
        *state_counts.entry(st_key).or_insert(0) += 1;
        if is_left_out(&r.state) {
            left_out.push(r);
        } else {
            living_total += 1;
            let pk = if r.project.is_empty() { NO_PROJECT.into() } else { r.project.clone() };
            *project_counts.entry(pk).or_insert(0) += 1;
        }
    }

    let one = qstr(query, "seat");
    let state_filter = qstr(query, "state");
    let proj_filter = qstr(query, "project");
    let search_q = qstr(query, "q");
    let search_low = search_q.to_ascii_lowercase();
    let show_all = qstr(query, "all") == "1";
    let group_by = match qstr(query, "group").to_ascii_lowercase().as_str() {
        "project" => "project",
        "state" => "state",
        "family" => "family",
        _ => "none",
    };

    let mut shown: Vec<&AgentRow<'_>> = all_rows.iter().filter(|r| {
        if !one.is_empty() {
            return r.seat == one;
        }
        if !state_filter.is_empty() {
            if !r.state.eq_ignore_ascii_case(&state_filter) { return false; }
        } else if !show_all && is_left_out(&r.state) {
            return false;
        }
        if !proj_filter.is_empty() {
            let pk = if r.project.is_empty() { NO_PROJECT } else { &r.project };
            if !pk.eq_ignore_ascii_case(&proj_filter) { return false; }
        }
        if !search_low.is_empty() {
            let hay = format!("{} {} {} {} {} {}", r.seat, r.project, r.family, r.model, r.program, r.state).to_ascii_lowercase();
            if !hay.contains(&search_low) { return false; }
        }
        true
    }).collect();

    // Sort worst first: active actionable faults first (red Memory carry, then other active red problems, then active
    // core faults), followed by active healthy agents, then calm sleeping/parked/paused agents.
    let active_carry_bad = |r: &AgentRow<'_>| !is_inactive(&r.state) && r.eleven.iter().any(|d| d.key == "carry" && d.dot == "bad");
    let prob_rank = |r: &AgentRow<'_>| match r.problem { Some(("bad", _)) => 0u8, Some(("warn", _)) => 1, _ => 2 };
    let bad_count = |r: &AgentRow<'_>| r.eleven.iter().filter(|d| d.dot == "bad").count() + r.caps.iter().filter(|d| d.dot == "bad").count();
    let unk_count = |r: &AgentRow<'_>| r.eleven.iter().filter(|d| d.dot == "unknown").count() + r.caps.iter().filter(|d| d.dot == "unknown").count();
    shown.sort_by(|a, b| {
        (!active_carry_bad(a)).cmp(&(!active_carry_bad(b)))
            .then_with(|| (!needs_attention(a)).cmp(&(!needs_attention(b))))
            .then_with(|| is_inactive(&a.state).cmp(&is_inactive(&b.state)))
            .then_with(|| prob_rank(a).cmp(&prob_rank(b)))
            .then_with(|| a.worst.cmp(&b.worst))
            .then_with(|| bad_count(b).cmp(&bad_count(a)))
            .then_with(|| unk_count(b).cmp(&unk_count(a)))
            .then_with(|| seat_order(&a.state).cmp(&seat_order(&b.state)))
            .then_with(|| a.seat.cmp(&b.seat))
    });

    // Summary counts + "not read" once-only count & reasons.
    // `need_attention` counts only actionable faults; `healthy = shown - need_attention`;
    // `with_unread` is orthogonal so an optional unread sensor never erases healthy agents.
    let (mut need_attention, mut with_unread) = (0usize, 0usize);
    let mut unread_by_dot: BTreeMap<&'static str, (usize, String)> = BTreeMap::new();
    let mut helpers_unread = 0usize;
    for r in &shown {
        let mut has_unk = false;
        for d in &r.eleven {
            if d.dot == "unknown" {
                let is_na_carry = d.key == "carry" && d.reading.contains("has no memory carry mechanism");
                if !is_na_carry {
                    has_unk = true;
                }
                let e = unread_by_dot.entry(d.label).or_insert_with(|| (0, d.reading.clone()));
                e.0 += 1;
            }
        }
        if r.agents_why.is_some() { helpers_unread += 1; }
        if needs_attention(r) { need_attention += 1; }
        if has_unk { with_unread += 1; }
    }
    let healthy = shown.len().saturating_sub(need_attention);
    let partial = need_attention;

    // Auto-drop uniform identity columns when >= 2 rows are visible, stating each dropped value ONCE in the header!
    type ColGetter = for<'r> fn(&'r AgentRow<'_>) -> &'r str;
    let col_defs: [(&str, &str, ColGetter); 4] = [
        ("project", "Project", |r| r.project.as_str()),
        ("program", "Harness", |r| r.program.as_str()),
        ("family", "Family", |r| r.family.as_str()),
        ("window", "Window", |r| r.window.as_str()),
    ];
    let mut active_cols: Vec<(&str, &str, ColGetter)> = Vec::new();
    let mut uniform_notes: Vec<String> = Vec::new();
    for &(col_key, col_label, getter) in &col_defs {
        let col_label = if col_key == "program" && shown.iter().any(|r| r.raw["harness"] != r.program) {
            "Program"
        } else { col_label };
        let mut distinct: BTreeSet<&str> = BTreeSet::new();
        let mut any_empty = false;
        for r in &shown {
            let v = getter(r).trim();
            if v.is_empty() { any_empty = true; } else { distinct.insert(v); }
        }
        if shown.len() >= 2 && distinct.len() == 1 && !any_empty {
            let val = distinct.into_iter().next().unwrap_or("");
            uniform_notes.push(format!("{col_key}: {val}"));
        } else if !distinct.is_empty() {
            active_cols.push((col_key, col_label, getter));
        }
    }

    // Header
    let sub = format!(
        "{living_total} living agent{}, {} archived, gone or retired",
        if living_total == 1 { "" } else { "s" },
        left_out.len(),
    );
    out.push_str(&h1_with_age("Agents", &sub, age_s));
    if data.state == "unknown" && all_rows.is_empty() {
        let why = data.sources.iter().find_map(|s| s.why.as_deref()).unwrap_or("backing store not found");
        let _ = write!(out, r#"<p class="notice warn">{} {}</p>"#, pill("warn", "UNKNOWN"), esc(why));
    }

    // Compact stats + once-only "not read" explanation + uniform banner.
    let _ = write!(
        out,
        r#"<p class="stats"><b>{} shown</b> &middot; <b class="ok">{healthy} healthy</b> &middot; <b class="warn">{partial} need attention</b> &middot; <b>{with_unread} with unread sensors</b></p>"#,
        shown.len(),
    );
    if !unread_by_dot.is_empty() || helpers_unread > 0 {
        let mut bits: Vec<String> = unread_by_dot
            .iter()
            .map(|(lab, (n, why))| format!("{n} {lab} ({})", clip(why, 48)))
            .collect();
        if helpers_unread > 0 {
            bits.push(format!("{helpers_unread} helpers (no bound child census)"));
        }
        let _ = write!(out, r#"<p class="sub ag-nr">Not read: {}.</p>"#, esc(&bits.join(" · ")));
    }
    if !uniform_notes.is_empty() {
        let _ = write!(
            out,
            r#"<p class="ag-uniform">All {} shown — {}</p>"#,
            shown.len(),
            esc(&uniform_notes.join(" · ")),
        );
    }
    if let Some(why) = opt_str(&data.facts, "memos_why") {
        let _ = write!(out, r#"<p class="notice warn">Running and cap did not read: {}.</p>"#, esc(why));
    }

    // Operational links (Readiness, Orca, Notary, Claims moved to /health — crisp links where each stood!).
    let rd_verdict = data.facts.get("readiness").and_then(|v| v.get("verdict")).and_then(Value::as_str);
    let rd_badge = rd_verdict.map_or_else(String::new, |v| {
        let c = match v { "READY" => "ok", "NOT READY" => "bad", _ => "warn" };
        format!(r#" <span class="pill {c}">{}</span>"#, esc(v))
    });
    let orca_badge = data.facts.get("orca").and_then(|o| o.get("color")).and_then(Value::as_str).map_or_else(String::new, |c| {
        let (cls, w) = match c { "green" => ("ok", "current"), "red" => ("bad", "behind"), _ => ("warn", "check") };
        format!(r#" <span class="pill {cls}">{w}</span>"#)
    });
    let notary_altered = has_notary_altered(data, &all_rows);
    let notary_badge = if notary_altered { r#" <span class="pill bad">ALTERED</span>"# } else { "" };
    let claims_n = count_claims(data, &all_rows);
    let claims_lbl = if claims_n > 0 { format!("Claims ({claims_n})") } else { "Claims".into() };
    let _ = write!(
        out,
        r#"<p class="ag-ops"><a href="/health#readiness">Readiness{rd_badge}</a> &middot; <a href="/health#orca">Orca{orca_badge}</a> &middot; <a href="/health#notary">Notary{notary_badge}</a> &middot; <a href="/health#claims">{claims_lbl}</a> &middot; <a href="/capacity">Capacity</a> &middot; <a href="/projects">Projects</a></p>"#,
    );

    // Controls: group switch + state filter chips + project filter chips + GET search (zero JS!).
    out.push_str(r#"<div class="ag-bar"><div class="chips">"#);
    for (gk, gl) in [("none", "Worst first"), ("project", "By project"), ("state", "By state"), ("family", "By family")] {
        out.push_str(&chip(group_by == gk, &seats_href(gk, &state_filter, &proj_filter, &search_q, show_all), gl));
    }
    out.push_str("</div>");
    let _ = write!(
        out,
        r#"<form class="ag-find" method="get" action="/seats">{}{}{}{}<input name="q" value="{}" placeholder="Filter agents" aria-label="Filter agents"><button type="submit" class="pill">Find</button></form></div>"#,
        if group_by != "none" { format!(r#"<input type="hidden" name="group" value="{}">"#, esc(group_by)) } else { String::new() },
        if !state_filter.is_empty() { format!(r#"<input type="hidden" name="state" value="{}">"#, esc(&state_filter)) } else { String::new() },
        if !proj_filter.is_empty() { format!(r#"<input type="hidden" name="project" value="{}">"#, esc(&proj_filter)) } else { String::new() },
        if show_all { r#"<input type="hidden" name="all" value="1">"# } else { "" },
        esc(&search_q),
    );

    // State chips with counts (?state=Asleep keeps working!)
    out.push_str(r#"<div class="chips">"#);
    out.push_str(&chip(state_filter.is_empty() && one.is_empty(), &seats_href(group_by, "", &proj_filter, &search_q, show_all), &format!("Living {living_total}")));
    let mut state_order_keys: Vec<String> = SEAT_TONES.iter().filter(|&&(n, _)| state_counts.contains_key(n)).map(|&(n, _)| n.to_owned()).collect();
    for k in state_counts.keys() { if !state_order_keys.contains(k) { state_order_keys.push(k.clone()); } }
    for st_name in &state_order_keys {
        let n = state_counts.get(st_name).copied().unwrap_or(0);
        out.push_str(&chip(
            state_filter.eq_ignore_ascii_case(st_name),
            &seats_href(group_by, st_name, &proj_filter, &search_q, show_all),
            &format!("{st_name} {n}"),
        ));
    }
    if !left_out.is_empty() {
        out.push_str(&chip(show_all, &seats_href(group_by, "", &proj_filter, &search_q, !show_all), if show_all { "Hide archived" } else { "Show all" }));
    }
    out.push_str("</div>");

    // Project chips when > 1 project
    if project_counts.len() > 1 || !proj_filter.is_empty() {
        out.push_str(r#"<div class="chips">"#);
        out.push_str(&chip(proj_filter.is_empty(), &seats_href(group_by, &state_filter, "", &search_q, show_all), "All projects"));
        for (pk, n) in &project_counts {
            out.push_str(&chip(
                proj_filter.eq_ignore_ascii_case(pk),
                &seats_href(group_by, &state_filter, pk, &search_q, show_all),
                &format!("{pk} {n}"),
            ));
        }
        out.push_str("</div>");
    }

    // Legend explaining marks + 11-dot order.
    out.push_str(r#"<p class="tkey"><i class="d g">●</i> ok <i class="d y">◐</i> partial <i class="d r">●</i> broken <i class="d u">·</i> not read &middot; <small>11 dots: Hk hooks, Ru rules, Sk skills, Mp MCPs, Ca Memory carry, Pr project, Fc face, Nm name, Cr cred, Wt waiter, Hr harness. Click any line to open details.</small></p>"#);

    if shown.is_empty() {
        out.push_str(r#"<p class="sub">No matching agents.</p>"#);
    } else {
        // Paginate ONLY when > 60 rows match (e.g. ?all=1 with 130+ archived/gone seats); all <= 60 living agents fit on one page.
        const ALL_PAGE_SIZE: usize = 40;
        let total_shown = shown.len();
        let page_rows: Vec<&AgentRow<'_>> = if total_shown > 60 {
            let max_page = total_shown.saturating_sub(1) / ALL_PAGE_SIZE;
            let page = qstr(query, "page").parse::<usize>().unwrap_or(0).min(max_page);
            let start = page * ALL_PAGE_SIZE;
            let end = ((page + 1) * ALL_PAGE_SIZE).min(total_shown);
            let base = seats_href(group_by, &state_filter, &proj_filter, &search_q, show_all);
            let joiner = if base.contains('?') { "&" } else { "?" };
            let mut links = Vec::new();
            if page > 0 { links.push(format!(r#"<a href="{base}{joiner}page={}">Previous</a>"#, page - 1)); }
            if page < max_page { links.push(format!(r#"<a href="{base}{joiner}page={}">Next</a>"#, page + 1)); }
            let _ = write!(out, r#"<p class="notice">Rows {}-{end} of {total_shown}. {}</p>"#, start + 1, links.join(" | "));
            shown[start..end].to_vec()
        } else {
            shown
        };

        // Compute grid classes for full desktop (`ag-c{ncol}`) and compact desktop (`ag-m{md_col}` when family/window hide).
        let ncol = active_cols.len();
        let md_col = active_cols.iter().filter(|&&(k, _, _)| !matches!(k, "family" | "window")).count();
        let _ = write!(out, r#"<div class="ag-list ag-c{ncol} ag-m{md_col}"><div class="agh"><span class="mf" title="Mood"></span><span>Agent</span><span>State &amp; now</span><span class="sp">24h</span><span>Helpers</span>"#);
        for &(col_key, col_label, _) in &active_cols {
            let hide = if matches!(col_key, "family" | "window") { r#" class="m""# } else { "" };
            let _ = write!(out, r#"<span data-col="{col_key}"{hide}>{}</span>"#, esc(col_label));
        }
        out.push_str(r#"<span>Last</span><span class="ag-dots">"#);
        for &(_, abbr, full) in ELEVEN_DOTS {
            let _ = write!(out, r#"<i title="{}">{abbr}</i>"#, esc(full));
        }
        out.push_str("</span></div>");

        // Group rows if requested, else flat worst-first list.
        let shown_len_compact = page_rows.len() > 15 && one.is_empty();
        let mut grouped: Vec<(Option<String>, Vec<&AgentRow<'_>>)> = Vec::new();
        if group_by == "none" {
            grouped.push((None, page_rows.clone()));
        } else {
            let mut map: BTreeMap<String, Vec<&AgentRow<'_>>> = BTreeMap::new();
            for r in &page_rows {
                let gk = match group_by {
                    "project" => if r.project.is_empty() { NO_PROJECT.into() } else { r.project.clone() },
                    "state" => if r.state.is_empty() { "Unknown".into() } else { r.state.clone() },
                    "family" => if r.family.is_empty() { "unknown".into() } else { r.family.clone() },
                    _ => String::new(),
                };
                map.entry(gk).or_default().push(*r);
            }
            for (k, v) in map { grouped.push((Some(k), v)); }
        }

        // A compact listing repeats the same warning reading on many rows: state each repeated text once beside the list
        // with how many rows carry it, never once per row. The header's "Not read" line already carries the carry N/A; a
        // reading carried by only one row stays on that row.
        let mut grouped_dots: BTreeSet<(String, String)> = BTreeSet::new();
        let mut grouped_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut grouped_whys: BTreeMap<String, usize> = BTreeMap::new();
        if shown_len_compact {
            let mut dot_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
            for r in &page_rows {
                // The dots this compact row would print, in draw order (the same choices draw_agent_item makes).
                // Compact rows group by what they DISPLAY (the clipped reading): readings that differ only past
                // the clip (e.g. nine harness-behind warnings whose tail names each seat) show the same text.
                let mut row_keys: BTreeSet<(String, String)> = BTreeSet::new();
                let cap_of = |d: &DotReading| if d.label == "Memory carry" { if d.dot == "ok" { 28 } else { 64 } } else { 54 };
                let mut note = |d: &DotReading| {
                    if !is_grouped_row_text(d) { row_keys.insert((d.label.to_owned(), clip(&d.reading, cap_of(d)))); }
                };
                for c in &r.caps {
                    let chosen = if c.dot == "unknown" { r.eleven.iter().find(|d| d.key == c.key && d.dot != "unknown").unwrap_or(c) } else { c };
                    if chosen.dot != "ok" && chosen.dot != "unknown" { note(chosen); }
                }
                for d in &r.eleven {
                    if d.key == "carry" || (!matches!(d.key, "hooks" | "rules" | "skills" | "mcps") && d.dot != "ok" && d.dot != "unknown") {
                        note(d);
                    } else if matches!(d.key, "hooks" | "rules" | "skills" | "mcps") && d.dot != "ok" {
                        if let Some(c) = r.caps.iter().find(|c| c.key == d.key) {
                            if c.dot != "unknown" && c.reading != d.reading { note(d); }
                        }
                    }
                }
                for k in row_keys {
                    *dot_counts.entry(k).or_insert(0) += 1;
                }
                if let Some(w) = &r.agents_why {
                    *grouped_whys.entry(w.clone()).or_insert(0) += 1;
                }
            }
            for (k, n) in dot_counts {
                if n >= 2 {
                    grouped_dots.insert(k.clone());
                    grouped_counts.insert(k, n);
                }
            }
        }
        let ctx = AgentDrawCtx {
            active_cols: &active_cols,
            door,
            can_dm,
            compact_ok_dots: shown_len_compact,
            zone,
            grouped_dots: &grouped_dots,
            grouped_whys: &grouped_whys,
        };
        for (gname, rows) in grouped {
            if let Some(ref gn) = gname {
                let kids_n: usize = rows.iter().map(|r| r.ordinary.len() + r.swarms.values().map(Vec::len).sum::<usize>()).sum();
                let title_html = if group_by == "project" && gn != NO_PROJECT {
                    format!(r#"<a href="/projects?q={}">{}</a>"#, qenc(gn), esc(gn))
                } else {
                    esc(gn)
                };
                let _ = write!(
                    out,
                    r#"<div class="ag-grp">{title_html} <small>{} agent{}{}</small></div>"#,
                    rows.len(),
                    if rows.len() == 1 { "" } else { "s" },
                    if kids_n > 0 { format!(", {kids_n} helpers") } else { String::new() },
                );
            }
            for r in rows {
                let open_attr = if !one.is_empty() && r.seat == one { " open" } else { "" };
                draw_agent_item(r, &ctx, open_attr, out);
            }
        }
        out.push_str("</div>");
        // Each repeated compact-row text, once for the whole list, with how many rows carry it.
        let mut once: Vec<(String, usize)> = Vec::new();
        if shown_len_compact {
            for (why, n) in &grouped_whys {
                if *n >= 2 || is_grouped_agents_why(why) {
                    once.push((format!("agents not read: {why}"), *n));
                }
            }
            let stale_hooks = page_rows.iter().filter(|r| r.eleven.iter().any(|d| d.key == "hooks" && d.dot != "ok" && d.reading.contains("hook record past stale window"))).count();
            if stale_hooks > 0 { once.push(("hooks answering: hook record past stale window (age on each row's hooks dot)".to_owned(), stale_hooks)); }
            for ((label, reading), n) in &grouped_counts {
                if label == "hooks answering" && reading.contains("hook record past stale window") { continue; }
                once.push((format!("{label}: {reading}"), *n));
            }
        }
        for (text, n) in once {
            let _ = write!(out, r#"<p class="sub ag-grouped">{} <small>({n} row{})</small></p>"#, esc(&text), if n == 1 { "" } else { "s" });
        }
    }

    // One collapsed fold for Gone, Archived, and Retired agents (unless already shown via ?all=1 / ?state= / ?seat=).
    if !show_all && state_filter.is_empty() && one.is_empty() && !left_out.is_empty() {
        let mut by_st: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &left_out { *by_st.entry(r.state.as_str()).or_insert(0) += 1; }
        let parts: Vec<String> = by_st.iter().map(|(k, n)| format!("{n} {}", k.to_ascii_lowercase())).collect();
        let _ = write!(
            out,
            r#"<details class="ag-folded"><summary>{} archived, gone or retired ({})</summary><p class="ag-fl">"#,
            left_out.len(),
            esc(&parts.join(", ")),
        );
        const FOLD_CAP: usize = 6;
        for (i, r) in left_out.iter().take(FOLD_CAP).enumerate() {
            if i > 0 { out.push_str(" · "); }
            let _ = write!(out, r#"<a href="?seat={}">{}</a> <small>({})</small>"#, qenc(&r.seat), esc(&r.seat), esc(&r.state));
        }
        if left_out.len() > FOLD_CAP {
            let _ = write!(out, r#" · … and {} more (<a href="?all=1">Show all</a>)"#, left_out.len() - FOLD_CAP);
        }
        out.push_str("</p></details>");
    }

    if door.is_none() {
        out.push_str(r#"<p class="sub">This page only reads until you sign in.</p>"#);
    }
    out.push_str(&same_cli(&["fleet seat list --json", "fleet capacity board", "fleet ready", "fleet dm SEAT"]));
}

type ColGetter = for<'r> fn(&'r AgentRow<'_>) -> &'r str;
type ColSpec = (&'static str, &'static str, ColGetter);

struct AgentDrawCtx<'a> {
    active_cols: &'a [ColSpec],
    door: Option<&'a str>,
    can_dm: bool,
    compact_ok_dots: bool,
    zone: &'a fleetd_infra::time::Zone,
    /// (label, reading) pairs carried identically by two or more compact rows: stated once beside the list.
    grouped_dots: &'a BTreeSet<(String, String)>,
    /// Counts of each helpers `agents_why` reason across the rows, for the same once-only statement.
    grouped_whys: &'a BTreeMap<String, usize>,
}

/// The repeated compact-row readings stated once for the whole list instead of on every row.
fn is_grouped_row_text(d: &DotReading) -> bool {
    (d.key == "hooks" && d.dot != "ok" && d.reading.contains("hook record past stale window"))
        || (d.key == "carry" && d.dot == "unknown" && d.reading.contains("has no memory carry mechanism"))
}
fn is_grouped_agents_why(w: &str) -> bool { w == "UNKNOWN: no unique live seat process was proved" }

/// Narrow first-column Mood face cell for the Agents list (from `roster::enrich_mood`):
/// fresh check-in draws its emoji face with word/said/age title; stale or missing never draws a face.
fn mood_face_cell(r: &Value, compact: bool) -> String {
    let m = &r["mood"];
    if !m.is_object() || m["level"].is_null() {
        let title = if compact { "no reading" } else { "no reading: the seat has not checked in" };
        return format!(r#"<span class="mf u" title="{title}">·</span>"#);
    }
    let word = m["mood"].as_str().unwrap_or("");
    let said = m["said"].as_str().unwrap_or("");
    let stale = m["stale"].as_bool() == Some(true);
    let title = if compact {
        if stale {
            "stale".to_owned()
        } else if !word.is_empty() {
            word.to_owned()
        } else {
            said.to_owned()
        }
    } else {
        let ago = m["age_s"].as_u64().map(|a| format!(", {} ago", ago_words(a))).unwrap_or_default();
        let base = if said.is_empty() || said == word {
            format!("{word}{ago}")
        } else {
            format!("{word}: {said}{ago}")
        };
        if stale { format!("stale: {base}, past mood.fresh_s") } else { base }
    };
    if stale {
        return format!(r#"<span class="mf u" title="{}">·</span>"#, esc(&title));
    }
    let face = m["face"].as_str().unwrap_or("");
    if face.is_empty() {
        format!(r#"<span class="mf u" title="{}">·</span>"#, esc(&title))
    } else {
        format!(r#"<span class="mf" title="{}">{}</span>"#, esc(&title), esc(face))
    }
}

fn draw_agent_item(r: &AgentRow<'_>, ctx: &AgentDrawCtx<'_>, open_attr: &str, out: &mut String) {
    let AgentDrawCtx { active_cols, door, can_dm, compact_ok_dots, zone, grouped_dots, grouped_whys } = *ctx;
    let _ = write!(out, r#"<details data-seat="{}"{open_attr}><summary>"#, esc(&r.seat));

    // Col 0: Narrow Mood face column
    out.push_str(&mood_face_cell(r.raw, compact_ok_dots));

    // Col 1: Face + Name
    let face_pfx = if r.face.is_empty() {
        String::new()
    } else if compact_ok_dots {
        format!("{} ", esc(&r.face))
    } else {
        format!(r#"<span class="face">{}</span> "#, esc(&r.face))
    };
    let _ = write!(out, r#"<span class="n">{face_pfx}<b>{}</b></span>"#, esc(if r.seat.is_empty() { "?" } else { &r.seat }));

    // Col 2: State & what it does now (state word is ALWAYS neutral; colour ONLY on the trouble phrase!)
    let st_label = if r.state.is_empty() { "?" } else { &r.state };
    if let Some((tone, ref msg)) = r.problem {
        let _ = write!(out, r#"<span class="s">{} · <span class="{tone}">{}</span></span>"#, esc(st_label), esc(msg));
    } else {
        let mood_word = r.raw["mood"]["mood"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("no reading") && r.raw["mood"]["stale"].as_bool() != Some(true));
        let now_txt = mood_word.map(|w| format!(" · {w}")).unwrap_or_default();
        let _ = write!(out, r#"<span class="s">{}{}</span>"#, esc(st_label), esc(&now_txt));
    }

    // Col 3: 24h activity strip
    let _ = write!(out, r#"<span class="sp">{}</span>"#, esc(&r.spark));

    // Col 4: Helpers ("1 of 4" or count or faint dot)
    let helpers_txt = match (r.running, r.cap) {
        (Some(run), Some(cap)) => format!("{run} of {cap}"),
        (Some(run), None) => format!("{run}"),
        _ => match r.kids {
            Some(n) => format!("{n} live"),
            None if !r.ordinary.is_empty() || !r.swarms.is_empty() => format!("{} live", r.ordinary.len() + r.swarms.values().map(Vec::len).sum::<usize>()),
            None if r.agents_why.is_some() => "·".into(),
            None => "0".into(),
        },
    };
    let _ = write!(out, "<span>{}</span>", esc(&helpers_txt));

    // Dynamic non-uniform identity cols
    for &(col_key, _, getter) in active_cols {
        let hide = if matches!(col_key, "family" | "window") { r#" class="m""# } else { "" };
        let val = getter(r);
        let _ = write!(out, "<span{hide}>{}</span>", esc(if val.is_empty() { "-" } else { val }));
    }

    // Last turn (with stale mark)
    let last_cls = if r.last_stale { r#" class="warn""# } else { "" };
    let stale_mark = if r.last_stale { " stale" } else { "" };
    let _ = write!(out, "<span{last_cls}>{}{stale_mark}</span>", esc(&r.last_str));

    // 11 aligned dots in fixed order (green is default color of .ag-dots i; only non-green carries a class)
    out.push_str(r#"<span class="ag-dots">"#);
    for d in &r.eleven {
        let glyph = dot_glyph(d.dot);
        let cls_attr = match d.dot { "ok" => "", "warn" => r#" class="y""#, "bad" => r#" class="r""#, _ => r#" class="u""# };
        if !compact_ok_dots || (d.key == "hooks" && d.dot == "ok") || (d.key == "carry" && d.dot == "bad") {
            let trait_k = if d.key == "cred" { "cred_home" } else { d.key };
            let col_attr = match d.dot { "ok" => "green", "warn" => "yellow", "bad" => "red", _ => "unknown" };
            let _ = write!(out, r#"<i{cls_attr} data-trait="{trait_k}" data-color="{col_attr}">{glyph}</i>"#);
        } else {
            let _ = write!(out, "<i{cls_attr}>{glyph}</i>");
        }
    }
    out.push_str("</span></summary><div><p>");

    // 1. Identity + role, provider, project link, baseload, cred_home, folder, reason, status, mood
    if compact_ok_dots {
        let mut parts: Vec<String> = Vec::new();
        if !r.model.is_empty() { parts.push(esc(&r.model)); }
        if !r.role.is_empty() { parts.push(esc(&r.role)); }
        if r.baseload { parts.push("baseload".into()); }
        if !r.folder.is_empty() { parts.push(esc(short_path(&r.folder))); }
        if !r.reason.is_empty() { parts.push(esc(&clip(&r.reason, 64))); }
        if r.held { parts.push("held".into()); }
        out.push_str(&parts.join(" · "));
    } else {
        out.push_str("Family · Model · Program · Window:<br>");
        let _ = write!(
            out,
            "{} · {} · {} · {}",
            esc(if r.family.is_empty() { "-" } else { &r.family }),
            esc(if r.model.is_empty() { "-" } else { &r.model }),
            esc(if r.program.is_empty() { "-" } else { &r.program }),
            esc(if r.window.is_empty() { "-" } else { &r.window }),
        );
        if let Some(harness) = r.raw["harness"].as_str().filter(|h| !h.is_empty() && *h != r.program) {
            let _ = write!(out, " · Harness: {}", esc(harness));
        }
        if !r.role.is_empty() { let _ = write!(out, " · {}", esc(&r.role)); }
        if !r.provider.is_empty() && r.provider != r.family { let _ = write!(out, " · {}", esc(&r.provider)); }
        if !r.project.is_empty() {
            let _ = write!(out, r#" · <a href="/projects?q={}">{}</a>"#, qenc(&r.project), esc(&r.project));
        }
        if r.baseload { out.push_str(" · baseload"); }
        if !r.cred_home.is_empty() { let _ = write!(out, " · {}", esc(&r.cred_home)); }
        if !r.folder.is_empty() && r.folder != r.cred_home { let _ = write!(out, " · {}", free_text(&r.folder)); }
        if !r.reason.is_empty() { let _ = write!(out, " · {}", free_text(&clip(&r.reason, 120))); }
        if r.held { out.push_str(" · held"); }
    }
    // The seat's land share over the window (crate::land_share::card_field), on the rows of seats the door decided for.
    if let Some(lands) = r.raw.get("lands").and_then(|l| l.get("text")).and_then(Value::as_str) {
        let _ = write!(out, " · {}", esc(lands));
    }
    if r.code_word != "on" && r.code_word != "n/a" && (!compact_ok_dots || r.code_cls == "bad") {
        let _ = write!(out, " · code {}", esc(&r.code_word));
        if !r.code_why.is_empty() { let _ = write!(out, " ({})", esc(&clip(&r.code_why, 70))); }
    }
    if r.can != "ok" && r.can != "unknown" {
        let _ = write!(out, " · {}", esc(&r.can));
        if let Some(end) = r.can_end { let _ = write!(out, " until {}", local_time_html(end, zone)); }
        if !r.can_text.is_empty() && !compact_ok_dots { let _ = write!(out, " ({})", esc(&clip(&r.can_text, 70))); }
    } else if r.can == "unknown" && !r.can_text.is_empty() && !compact_ok_dots {
        let _ = write!(out, " · {}", esc(&clip(&r.can_text, 50)));
    }
    if !r.last_why.is_empty() && !compact_ok_dots { let _ = write!(out, " · {}", esc(&clip(&r.last_why, 50))); }
    if let Some(m) = r.raw.get("mood").and_then(Value::as_object) {
        let word = m.get("mood").and_then(Value::as_str).unwrap_or("");
        let said = m.get("said").and_then(Value::as_str).unwrap_or("");
        let face = m.get("face").and_then(Value::as_str).unwrap_or("");
        let lvl = m.get("level").and_then(as_u64);
        let age = m.get("age_s").and_then(as_u64);
        let stale = m.get("stale").and_then(Value::as_bool) == Some(true);
        let skip_empty_mood = compact_ok_dots && word.eq_ignore_ascii_case("no reading") && lvl.is_none();
        if !skip_empty_mood && (!word.is_empty() || lvl.is_some()) {
            out.push_str(" · ");
            if !face.is_empty() && !stale { let _ = write!(out, "{} ", esc(face)); }
            let _ = write!(out, "{}", esc(word));
            if let Some(l) = lvl { let _ = write!(out, " {l}/5"); }
            if let Some(a) = age { let _ = write!(out, " {} ago", ago_words(a)); }
            if stale { out.push_str(" stale"); }
            if !said.is_empty() && said != word && !compact_ok_dots { let _ = write!(out, ": {}", esc(&clip(said, 90))); }
        }
    }
    out.push_str("</p><p>");

    // 2. All 9 capabilities + Memory carry + any non-green extra traits.
    // When > 15 agents are drawn on one overview, compact all-green and all-unread sensors into short lists
    // (preserving full readings for Memory carry and every red/amber sensor, plus a ?seat=NAME link for the full card).
    let mut first_dot = true;
    let mut ok_n: usize = 0;
    let mut unk_n: usize = 0;
    let mut bad_shown: usize = 0;
    let mut bad_extra: usize = 0;
    let mut write_dot = |d: &DotReading, max_rd: usize| {
        let age = d.age_s.map_or_else(String::new, |a| format!(" {}", ago_words(a)));
        if compact_ok_dots && d.dot == "ok" && d.key != "carry" {
            ok_n += 1;
            return;
        }
        if compact_ok_dots && d.dot == "unknown" && d.key != "carry" {
            unk_n += 1;
            return;
        }
        // Repeated compact-row texts are said once beside the list, never on every row: the header's Not read line already
        // names the carry N/A; the list's once-notes state the other two.
        if compact_ok_dots && is_grouped_row_text(d) {
            return;
        }
        if compact_ok_dots && grouped_dots.contains(&(d.label.to_owned(), clip(&d.reading, max_rd))) {
            return;
        }
        if compact_ok_dots && d.key != "carry" && bad_shown >= 1 {
            bad_extra += 1;
            return;
        }
        if d.key != "carry" { bad_shown += 1; }
        if !first_dot { out.push_str(" · "); }
        first_dot = false;
        let rd = clip(&d.reading, max_rd);
        match d.dot {
            "bad" => { let _ = write!(out, r#"<b class="r">{}: {}{age}</b>"#, esc(d.label), esc(&rd)); }
            "warn" => { let _ = write!(out, r#"<b class="y">{}: {}{age}</b>"#, esc(d.label), esc(&rd)); }
            "unknown" => { let _ = write!(out, "{}: {}{age}", esc(d.label), esc(if rd == "not read" { "—" } else { &rd })); }
            _ => { let _ = write!(out, "{}: {}{age}", esc(d.label), esc(&rd)); }
        }
    };
    let max_bad = if compact_ok_dots { 54 } else { 96 };
    if let Some(carry) = r.eleven.iter().find(|d| d.key == "carry") {
        write_dot(carry, if carry.dot == "ok" { 28 } else if compact_ok_dots { 64 } else { 80 });
    }
    for c in &r.caps {
        let chosen = if c.dot == "unknown" {
            r.eleven.iter().find(|d| d.key == c.key && d.dot != "unknown").unwrap_or(c)
        } else {
            c
        };
        let rd_cap = if chosen.dot == "ok" && !(chosen.key == "hooks" && chosen.reading.contains("unanswered")) { 22 } else { max_bad };
        write_dot(chosen, rd_cap);
    }
    for d in &r.eleven {
        if !matches!(d.key, "hooks" | "rules" | "skills" | "mcps" | "carry") && d.dot != "ok" {
            write_dot(d, max_bad);
        } else if matches!(d.key, "hooks" | "rules" | "skills" | "mcps") && d.dot != "ok" {
            if let Some(c) = r.caps.iter().find(|c| c.key == d.key) {
                if c.dot != "unknown" && c.reading != d.reading {
                    write_dot(d, max_bad);
                }
            }
        }
    }
    if bad_extra > 0 {
        if !first_dot { out.push_str(" · "); }
        first_dot = false;
        let _ = write!(out, "+{bad_extra} more");
    }
    if ok_n > 0 {
        if !first_dot { out.push_str(" · "); }
        first_dot = false;
        let _ = write!(out, "{ok_n} ok");
    }
    if unk_n > 0 {
        if !first_dot { out.push_str(" · "); }
        let _ = write!(out, "{unk_n} not read");
    }
    if compact_ok_dots && !can_dm && door.is_none() && !r.seat.is_empty() {
        let _ = write!(out, r#" · <a href="?seat={}">card</a>"#, qenc(&r.seat));
    }
    out.push_str("</p>");

    // 3. Helpers, swarms, agents_why (NEVER drawn as none!), and process tree.
    let fmt_agent = |a: &TeamAgent| format!("<b>{}</b> <small>{}, {} ago</small>", esc(&a.label), esc(&a.kind), ago_words(a.age_s));
    if let Some(w) = &r.agents_why {
        let grouped_why = compact_ok_dots && (is_grouped_agents_why(w) || grouped_whys.get(w).copied().unwrap_or(0) >= 2);
        if !grouped_why {
            let _ = write!(out, "<p>agents not read: {}</p>", esc(w));
        }
    } else if !r.ordinary.is_empty() || !r.swarms.is_empty() {
        out.push_str("<p>");
        let mut bits: Vec<String> = r.ordinary.iter().map(fmt_agent).collect();
        for (sid, ags) in &r.swarms {
            let items: Vec<String> = ags.iter().map(fmt_agent).collect();
            bits.push(format!("<b>swarm {}</b> ({} agents: {})", esc(sid), ags.len(), items.join("; ")));
        }
        out.push_str(&bits.join(" · "));
        out.push_str("</p>");
    }
    match r.raw.get("processes") {
        Some(Value::Array(arr)) if !arr.is_empty() => {
            if compact_ok_dots {
                let p0 = pick(&arr[0], &["pid"]);
                let c0 = pick(&arr[0], &["cli"]);
                let extra = arr.len().saturating_sub(1);
                let _ = write!(
                    out,
                    "<p>{} pid {}{}</p>",
                    esc(if c0.is_empty() { "agent" } else { &c0 }),
                    esc(&p0),
                    if extra > 0 { format!(" (+{extra})") } else { String::new() },
                );
            } else {
                let mut lis = String::new();
                for node in arr { process_li(node, &mut lis, 0); }
                let _ = write!(out, r#"<div class="ag-proc"><ul>{lis}</ul></div>"#);
            }
        }
        Some(Value::String(txt)) if !txt.is_empty() => {
            let _ = write!(out, r#"<div class="ag-proc"><ul><li>{}</li></ul></div>"#, esc(txt));
        }
        _ => {}
    }

    // 4. Owner actions (ONLY for a reader who may act! Never widen console.write_routes!) + card link
    if !r.seat.is_empty() && (can_dm || door.is_some()) {
        let show_hold = door.is_some() && (r.held || !compact_ok_dots);
        out.push_str(r#"<p class="ag-act">"#);
        if compact_ok_dots {
            let _ = write!(out, r#"<a href="?seat={}">card</a>"#, qenc(&r.seat));
        }
        if can_dm {
            let _ = write!(out, r#"<a href="/chat?room=dm-{}">Message</a>"#, qenc(&r.seat));
        }
        if let Some(d) = door {
            if show_hold {
                let (mark, word) = if r.held { ("&#9745;", "held") } else { ("&#9744;", "hold") };
                let _ = write!(out, r#"<a href="{}">{mark} {word}</a>"#, esc(&format!("{d}?seat={}&held={}", qenc(&r.seat), i32::from(r.held))));
            }
            let _ = write!(out, r#"<a href="{}">{}</a>"#, esc(&format!("{d}?seat={}", qenc(&r.seat))), if compact_ok_dots { "door" } else { "open door" });
        }
        out.push_str("</p>");
    }

    out.push_str("</div></details>");
}

fn short_path(p: &str) -> &str {
    if p.len() <= 28 { return p; }
    let mut slashes = p.rmatch_indices('/');
    let _ = slashes.next();
    slashes.next().map_or(p, |(i, _)| &p[i..])
}

fn has_notary_altered(data: &PageData, all: &[AgentRow<'_>]) -> bool {
    if let Some(lines) = data.facts.get("notary").and_then(|n| n.get("lines")).and_then(Value::as_array) {
        if lines.iter().any(|it| it.get("rc").and_then(Value::as_i64) == Some(1)) { return true; }
    }
    all.iter().any(|r| r.raw.get("notary").and_then(|n| n.get("rc")).and_then(Value::as_i64) == Some(1))
}

fn count_claims(data: &PageData, all: &[AgentRow<'_>]) -> usize {
    let top = rows_of(data, "claims").iter().filter(|c| !pick(c, &["resource", "what"]).is_empty()).count();
    let per_seat: usize = all.iter().map(|r| {
        r.raw.get("claims").and_then(Value::as_array).map_or(0, |a| {
            a.iter().filter(|c| match c { Value::String(s) => !s.is_empty(), _ => !pick(c, &["resource", "what"]).is_empty() }).count()
        })
    }).sum();
    top + per_seat
}

// -- /health operational sections (moved from /seats: Readiness, Orca, Notary, Claims) ------

/// Render Readiness, Orca version, Notary (with ALTERED red), and Claims (with holder + time left)
/// for `/health` from the `ops` map attached by `http.rs`.
pub(crate) fn draw_health_ops(ops: &Map<String, Value>) -> String {
    let data = PageData { state: "ok".into(), sources: Vec::new(), facts: ops.clone() };
    let all: Vec<&Value> = rows_of(&data, "records").iter().collect();
    let mut out = String::from(r#"<h2>Fleet readiness &amp; operations <small><a href="/seats">Agents</a></small></h2><div class="nodes">"#);
    out.push_str(&render_readiness(&data, &all));
    out.push_str(&render_orca(&data));
    out.push_str(&render_notary(&data, &all));
    out.push_str("</div>");
    out.push_str(&render_claims(&data, &all));
    out
}

fn render_readiness(data: &PageData, all: &[&Value]) -> String {
    let mut rows: Vec<(String, String, String)> = Vec::new();
    let verdict: String;
    if let Some(obj) = data.facts.get("readiness").and_then(Value::as_object) {
        verdict = obj.get("verdict").and_then(Value::as_str).unwrap_or("CAN'T TELL").to_owned();
        if let Some(arr) = obj.get("signals").and_then(Value::as_array) {
            for s in arr { rows.push((pick(s, &["signal"]), pick(s, &["state"]), pick(s, &["said"]))); }
        }
    } else {
        let (mut owed, mut working, mut listening, mut down_i, mut red) = (0usize, 0, 0, 0, false);
        let mut trouble = Vec::new();
        for r in all {
            let st = pick(r, &["state", "status"]);
            if st.eq_ignore_ascii_case("working") { working += 1; } else if st.eq_ignore_ascii_case("listening") { listening += 1; }
            if is_down_intent(&st) { down_i += 1; continue; }
            owed += 1;
            if is_trouble(&st) {
                if is_proven_down(&st) { red = true; }
                trouble.push(format!("{} ({})", pick(r, &["seat"]), st.to_ascii_lowercase()));
            }
        }
        let pane = match data.facts.get("panes").and_then(as_u64) {
            Some(n) => ("GREEN", format!("the pane host answered: {n} panes listed")),
            None => match data.facts.get("pane_error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(why) => ("UNKNOWN", why.to_owned()),
                None => ("UNKNOWN", "pane host is not bound to this console".into()),
            },
        };
        let s_st = if red { "RED" } else if !trouble.is_empty() { "UNKNOWN" } else { "GREEN" };
        let s_said = if trouble.is_empty() { format!("0 of {owed} owed seats are not proven up") }
            else { format!("{} of {owed} owed seats are not proven up: {}", trouble.len(), trouble.join(", ")) };
        rows = vec![
            ("pane host".into(), pane.0.into(), pane.1),
            ("seats".into(), s_st.into(), s_said),
            ("listeners".into(), "GREEN".into(), format!("{working} working, {listening} listening, {down_i} put down on purpose")),
            ("families".into(), "UNKNOWN".into(), "the readiness check is not bound to this console".into()),
            ("shared checkout".into(), "UNKNOWN".into(), "the readiness check is not bound to this console".into()),
        ];
        verdict = if rows.iter().any(|r| r.1 == "RED") { "NOT READY" } else if rows.iter().any(|r| r.1 == "UNKNOWN") { "CAN'T TELL" } else { "READY" }.into();
    }
    let vt = match verdict.as_str() { "READY" => "ok", "NOT READY" => "bad", _ => "warn" };
    let body: String = rows.iter().map(|(sig, st, said)| {
        let pt = match st.as_str() { "GREEN" => "ok", "RED" => "bad", _ => "warn" };
        format!(r#"<p class="sub">{} <b>{}</b>: {}</p>"#, pill(pt, st), esc(sig), esc(&clip(said, 600)))
    }).collect();
    format!(r#"<div class="node" id="readiness"><h3>Readiness {}</h3>{body}</div>"#, pill(vt, &verdict))
}

fn render_orca(data: &PageData) -> String {
    let Some(orca) = data.facts.get("orca").filter(|o| o.is_object()) else {
        return String::new();
    };
    let tone = |c: &str| match c { "green" => ("ok", "CURRENT"), "red" => ("bad", "BEHIND"), _ => ("warn", "CHECK") };
    let (cls, word) = tone(orca.get("color").and_then(Value::as_str).unwrap_or("yellow"));
    let mut body = format!(r#"<p class="sub">{}</p>"#, esc(&clip(orca.get("detail").and_then(Value::as_str).unwrap_or(""), 600)));
    for p in orca.get("parts").and_then(Value::as_array).into_iter().flatten() {
        let (pc, pw) = tone(p.get("color").and_then(Value::as_str).unwrap_or("yellow"));
        let _ = write!(body, r#"<p class="sub">{} {}</p>"#, pill(pc, pw), esc(&clip(p.get("detail").and_then(Value::as_str).unwrap_or(""), 600)));
    }
    format!(r#"<div class="node" id="orca" data-sensor="orca-version"><h3>Orca version {}</h3>{body}</div>"#, pill(cls, word))
}

fn render_notary(data: &PageData, shown: &[&Value]) -> String {
    let names: BTreeSet<String> = shown.iter().map(|r| pick(r, &["seat"])).collect();
    let mut lines: Vec<(Option<i64>, String)> = Vec::new();
    let mut why = None;
    if let Some(held) = data.facts.get("notary").and_then(Value::as_object) {
        why = held.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        if let Some(arr) = held.get("lines").and_then(Value::as_array) {
            for it in arr {
                let s = pick(it, &["seat"]);
                let line = pick(it, &["line"]);
                if !line.is_empty() && (s.is_empty() || names.contains(&s)) { lines.push((it.get("rc").and_then(Value::as_i64), line)); }
            }
        }
    }
    for r in shown {
        let Some(n) = r.get("notary") else { continue };
        match n {
            Value::Object(o) => {
                let line = o.get("line").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
                    .unwrap_or_else(|| format!("{} notary: {} entries recorded; check: {}", pick(r, &["seat"]), pick(n, &["entries"]), pick(n, &["check"])));
                lines.push((o.get("rc").and_then(Value::as_i64), line));
            }
            Value::String(s) if !s.is_empty() => lines.push((None, s.clone())),
            _ => {}
        }
    }
    let body = if !lines.is_empty() {
        lines.iter().map(|(rc, line)| {
            let (c, l) = match rc { Some(0) => ("ok", "record"), Some(1) => ("bad", "ALTERED"), _ => ("warn", "unchecked") };
            format!(r#"<p class="sub">{} {}</p>"#, pill(c, l), esc(&clip(line, 600)))
        }).collect()
    } else if let Some(w) = why {
        format!(r#"<p class="sub notice warn">The seats' notary logs did not read: {}</p>"#, esc(&w))
    } else {
        r#"<p class="sub">No seat shown here records its tool calls in a notary log (not listed in notary.seats with a proxy or hook notary log).</p>"#.into()
    };
    format!(r#"<div class="node" id="notary"><h3>Notary</h3>{body}{}</div>"#, same_cli(&["fleet notary status SEAT", "fleet notary digest SEAT"]))
}

fn render_claims(data: &PageData, all: &[&Value]) -> String {
    let mut out = String::from(r#"<section id="claims"><h2>Claims <small>who holds which lane or resource now</small></h2>"#);
    let unread = matches!(data.facts.get("claims"), Some(Value::Null)) || opt_str(&data.facts, "claims_why").is_some();
    let mut claims: Vec<(String, String, u64)> = Vec::new();
    for c in rows_of(data, "claims") {
        let res = pick(c, &["resource", "what"]);
        if !res.is_empty() { claims.push((res, pick(c, &["holder", "seat"]), c.get("left_s").and_then(as_u64).unwrap_or(0))); }
    }
    for r in all {
        let holder = pick(r, &["seat"]);
        for c in r.get("claims").and_then(Value::as_array).into_iter().flatten() {
            let res = match c { Value::String(s) => s.clone(), _ => pick(c, &["resource", "what"]) };
            if !res.is_empty() { claims.push((res, holder.clone(), c.get("left_s").and_then(as_u64).unwrap_or(0))); }
        }
    }
    claims.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if unread {
        out.push_str(r#"<p class="notice warn">The claims ledger could not be read. Nothing is shown rather than no claims.</p>"#);
    } else if claims.is_empty() {
        out.push_str(r#"<p class="sub">No live claims.</p>"#);
    } else {
        out.push_str(r#"<table class="cols"><tr><th>What</th><th>Held by</th><th>Left</th></tr>"#);
        for (res, holder, left_s) in &claims {
            let _ = write!(out, "<tr><td><code>{}</code></td><td>{}</td><td>{}</td></tr>", esc(res), esc(if holder.is_empty() { "?" } else { holder }), ago_words(*left_s));
        }
        out.push_str("</table>");
    }
    out.push_str("</section>");
    out
}

// -- /trace ---------------------------------------------------------------------------------
//
// The raw timeline, as `fleet q trace --json` draws it (a Chrome Trace Event document: `ph` X/i/b/e/s/f/C/M,
// `ts` and `dur` in microseconds). Every traceEvents row is listed whole, oldest first, in pages; the page
// only shapes the document for reading (names from its metadata events, durations, epochs as ISO), it never
// drops or summarises a row.

/// One traceEvents row, kept whole: its raw fields, the name its thread metadata declares, and its time.
pub(crate) struct TraceRow { ts_us: Option<i64>, dur_us: Option<i64>, ph: String, cat: String, name: String, seat: String, track: String, args: Option<Value> }

/// Microseconds per second: the trace document's `ts`/`dur` unit (Chrome Trace Event format).
const US_PER_S: i64 = 1_000_000;
/// Nanoseconds per microsecond, the precision `UtcTimestamp` takes.
const NS_PER_US: i64 = 1_000;

/// A `ts` as microseconds: the trace document's own integer, else an epoch (seconds or milliseconds) or an
/// ISO stamp through the same normalization the rest of the console reads times with.
fn parse_ts_us(v: &Value) -> Option<i64> {
    if let Some(us) = v.as_i64() { return Some(us); }
    epoch_secs(v).map(|secs| (secs * US_PER_S as f64).round() as i64)
}

fn trace_href(since: &str, until: &str, seat: &str, cat: &str, extra: Option<(&str, &str)>) -> String {
    let mut pairs: Vec<(&str, &str)> = [("since", since), ("until", until), ("seat", seat), ("cat", cat)]
        .into_iter().filter(|&(_, v)| !v.is_empty()).collect();
    if let Some((k, v)) = extra { if !v.is_empty() { pairs.push((k, v)); } }
    if pairs.is_empty() { "/trace".into() }
    else { format!("/trace?{}", pairs.into_iter().map(|(k, v)| format!("{}={}", qenc(k), qenc(v))).collect::<Vec<_>>().join("&")) }
}

fn us_iso(us: i64) -> String {
    UtcTimestamp::from_unix_parts(us.div_euclid(US_PER_S), (us.rem_euclid(US_PER_S) as u32) * NS_PER_US as u32)
        .map(|t| t.format_utc_seconds()).unwrap_or_default()
}

fn dur_words(us: i64) -> String {
    let ms = us as f64 / 1000.0;
    if ms >= 1000.0 { format!("{:.2}s", ms / 1000.0) } else { format!("{ms:.1}ms") }
}

/// The phase's own name (Chrome Trace Event format): what kind of row this is.
fn phase_word(ph: &str) -> &'static str {
    match ph {
        "X" => "complete",
        "i" | "I" => "instant",
        "b" | "B" => "begin",
        "e" | "E" => "end",
        "s" | "S" => "flow start",
        "f" | "F" => "flow end",
        "C" => "counter",
        "M" => "metadata",
        "n" => "async note",
        _ => "event",
    }
}

/// One row's table cells. Time is ISO from `ts_us`; Duration is only for rows that carry one (a complete slice
/// `X`, a counter's `dur`).
pub(crate) fn draw_trace_row_html(r: &TraceRow) -> String {
    let (time_text, time_title) = match r.ts_us {
        Some(us) => (us_iso(us), String::new()),
        None => (String::new(), String::new()),
    };
    let time_title = if time_title.is_empty() { String::new() } else { format!(r#" title="{}""#, esc(&time_title)) };
    let dur = match (r.ph.as_str(), r.dur_us) {
        ("X", Some(us)) => dur_words(us),
        (_, Some(us)) if us > 0 => dur_words(us),
        _ => "-".into(),
    };
    let args = r.args.as_ref().map(val_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into());
    format!(
        r#"<tr><td class="id" data-h="Time"{time_title}><code>{}</code></td><td class="seat" data-h="Seat" title="{}">{}</td><td data-h="Track">{}</td><td data-h="Kind"><span class="pill">{}</span></td><td data-h="Event">{}</td><td data-h="Duration">{}</td><td class="sub" data-h="Arguments"><code>{}</code></td></tr>"#,
        esc(&time_text), esc(&r.seat), esc(&r.seat), esc(&r.track),
        esc(format!("{} {}", r.ph, phase_word(&r.ph)).trim()), esc(&r.name), esc(&dur), esc(&args),
    )
}

/// Every row of the document, oldest first (the document lists metadata first and slices in build order),
/// with its thread's declared name on it.
fn trace_rows(data: &PageData) -> Vec<TraceRow> {
    let raw = rows_of(data, "rows");
    let mut names: BTreeMap<(i64, i64), String> = BTreeMap::new();
    for v in raw {
        let (Some(pid), Some(tid)) = (v.get("pid").and_then(Value::as_i64), v.get("tid").and_then(Value::as_i64)) else { continue };
        if let Some(name) = v.get("track").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            names.insert((pid, tid), name.to_owned());
        }
    }
    let mut rows: Vec<(usize, TraceRow)> = raw.iter().enumerate().map(|(ord, v)| {
        let ph = v.get("ph").and_then(Value::as_str).unwrap_or_default().to_owned();
        (ord, TraceRow {
            ts_us: v.get("ts").and_then(parse_ts_us),
            dur_us: v.get("dur").and_then(parse_ts_us),
            ph,
            cat: pick(v, &["cat"]),
            name: pick(v, &["name"]),
            seat: pick(v, &["seat"]),
            track: pick(v, &["track"]),
            args: v.get("args").filter(|a| !a.is_null()).cloned(),
        })
    }).collect();
    rows.sort_by(|(ao, a), (bo, b)| a.ts_us.cmp(&b.ts_us).then_with(|| ao.cmp(bo)));
    rows.into_iter().map(|(_, r)| r).collect()
}

/// /trace: the window chips and filter form, the document's counts, the seat strip, the kind strip, the raw
/// rows in pages of [`TRACE_PAGE_SIZE`], the notes and the CLI line that prints the same document.
pub(crate) fn draw_trace(data: &PageData, query: &Map<String, Value>, age_s: u64, out: &mut String) {
    let since_param = qopt(query, "since");
    let since = since_param.clone().unwrap_or_else(|| DEFAULT_SINCE.into());
    let (until, seat) = (qstr(query, "until"), qstr(query, "seat"));
    let cat = qopt(query, "cat").or_else(|| qopt(query, "kind")).unwrap_or_default();
    let all_rows = trace_rows(data);

    let all_seats: Vec<String> = all_rows.iter().filter(|r| !r.seat.is_empty() && r.seat != "bones")
        .map(|r| r.seat.clone()).collect::<BTreeSet<_>>().into_iter().take(24).collect();
    let filtered: Vec<&TraceRow> = all_rows.iter()
        .filter(|r| seat.is_empty() || r.seat == seat)
        .filter(|r| cat.is_empty() || r.cat == cat)
        .collect();
    let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &filtered { if !r.cat.is_empty() { *by_kind.entry(r.cat.as_str()).or_insert(0) += 1; } }

    let span = format!(
        "{} .. {}",
        opt_str(&data.facts, "from").unwrap_or(&since),
        opt_str(&data.facts, "until_ts").unwrap_or(if until.is_empty() { "now" } else { &until }),
    );
    out.push_str(&h1_with_age("Trace", &esc(&span), age_s));

    out.push_str(r#"<div class="chips">"#);
    for &w in TRACE_WINDOWS {
        out.push_str(&chip(since == w && until.is_empty(), &trace_href(w, "", &seat, &cat, None), w));
    }
    let cat_in = if cat.is_empty() { String::new() } else { format!(r#"<input type="hidden" name="cat" value="{}">"#, esc(&cat)) };
    let _ = write!(
        out,
        r#" {}</div><form class="find" method="get" action="/trace"><input name="since" value="{}" placeholder="since (e.g. 1h)" aria-label="Since"><input name="until" value="{}" placeholder="until (optional)" aria-label="Until"><input name="seat" value="{}" placeholder="seat (optional)" aria-label="Seat">{cat_in}<button type="submit">Apply</button></form>"#,
        chip(false, &trace_href(&since, &until, &seat, &cat, Some(("format", "json"))), "JSON"),
        esc(&since), esc(&until), esc(&seat),
    );

    let _ = write!(out, r#"<div class="stats"><b>{}</b> rows"#, filtered.len());
    for (k, n) in &by_kind { let _ = write!(out, " <b>{n}</b> {}", esc(k)); }
    if let Some(edges) = data.facts.get("edges").and_then(Value::as_object) {
        for (k, v) in edges { if let Some(n) = as_u64(v) { let _ = write!(out, " <b>{n}</b> {} edge", esc(k)); } }
    }
    out.push_str("</div>");

    if !all_seats.is_empty() {
        let _ = write!(out, r#"<div class="chips">{}"#, chip(seat.is_empty(), &trace_href(&since, &until, "", &cat, None), "All seats"));
        for name in &all_seats {
            out.push_str(&chip(seat == *name, &trace_href(&since, &until, name, &cat, None), name));
        }
        out.push_str("</div>");
    }

    let _ = write!(out, r#"<div class="chips">{}"#, chip(cat.is_empty(), &trace_href(&since, &until, &seat, "", None), "All kinds"));
    let extra: BTreeSet<&str> = all_rows.iter().filter(|r| !r.cat.is_empty() && !TRACE_CATEGORIES.contains(&r.cat.as_str())).map(|r| r.cat.as_str()).collect();
    for c in TRACE_CATEGORIES.iter().copied().chain(extra) {
        out.push_str(&chip(cat == c, &trace_href(&since, &until, &seat, c, None), c));
    }
    out.push_str("</div>");

    let max_page = filtered.len().saturating_sub(1) / TRACE_PAGE_SIZE;
    let page = qstr(query, "page").parse::<usize>().unwrap_or(0).min(max_page);
    let (start, end) = (page * TRACE_PAGE_SIZE, ((page + 1) * TRACE_PAGE_SIZE).min(filtered.len()));
    let shown = if start < filtered.len() { &filtered[start..end] } else { &[] };
    if filtered.len() > TRACE_PAGE_SIZE {
        let s_arg = since_param.as_deref().unwrap_or("");
        let mut links = Vec::new();
        if page > 0 { links.push(format!(r#"<a href="{}">Previous</a>"#, esc(&trace_href(s_arg, &until, &seat, &cat, Some(("page", &(page - 1).to_string())))))); }
        if page < max_page { links.push(format!(r#"<a href="{}">Next</a>"#, esc(&trace_href(s_arg, &until, &seat, &cat, Some(("page", &(page + 1).to_string())))))); }
        let _ = write!(out, r#"<p class="notice">Rows {}-{end} of {}. {}</p>"#, start + 1, filtered.len(), links.join(" | "));
    }

    if shown.is_empty() {
        let suf = if cat.is_empty() { String::new() } else { format!(" for category {}", esc(&cat)) };
        let _ = write!(out, r#"<p class="notice">No trace events in this window{suf}.</p>"#);
    } else {
        out.push_str(r#"<div class="scroll"><table class="cols"><tr><th>Time (UTC)</th><th>Seat</th><th>Track</th><th>Kind</th><th>Event</th><th>Duration</th><th>Arguments</th></tr>"#);
        for r in shown {
            out.push_str(&draw_trace_row_html(r));
        }
        out.push_str("</table></div>");
    }
    if let Some(notes) = data.facts.get("notes").and_then(Value::as_array).filter(|n| !n.is_empty()) {
        let lis: String = notes.iter().map(|n| format!("<li>{}</li>", esc(&val_str(n)))).collect();
        let _ = write!(out, r#"<details class="sub"><summary>Trace notes ({})</summary><ul>{lis}</ul></details>"#, notes.len());
    }
    let cmd = format!(
        "fleet q trace --since {since}{}{} --json",
        if until.is_empty() { String::new() } else { format!(" --until {until}") },
        if seat.is_empty() { String::new() } else { format!(" --seat {seat}") },
    );
    out.push_str(&same_cli(&[&cmd]));
}

// -- small shared formatting helpers --------------------------------------------------------

fn now_unix_s() -> f64 { UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0) }
fn age_since(now_s: f64, at_s: f64) -> u64 { if now_s.is_finite() && at_s.is_finite() { (now_s - at_s).max(0.0) as u64 } else { 0 } }
fn opt_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) }
fn st_in(st: &str, list: &[&str]) -> bool { let t = st.trim(); list.iter().any(|k| t.eq_ignore_ascii_case(k)) }
fn pill(cls: &str, text: &str) -> String { format!(r#"<span class="pill {cls}">{}</span>"#, esc(text)) }
fn chip(on: bool, href: &str, label: &str) -> String { format!(r#"<a class="pill{}" href="{}">{}</a>"#, if on { " ok" } else { "" }, esc(href), esc(label)) }

fn seat_face(data: &PageData, r: &Value, seat: &str) -> String {
    data.facts.get("faces").and_then(|f| f.get(seat)).and_then(Value::as_str)
        .filter(|face| !face.trim().is_empty()).map_or_else(|| pick(r, &["face"]), str::to_owned)
}

fn clip(s: &str, cap: usize) -> String {
    let Some((idx, _)) = s.char_indices().nth(cap) else { return s.to_owned() };
    let head = &s[..idx];
    let cut = head
        .rfind(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
        .filter(|&i| i >= idx / 2)
        .unwrap_or(idx);
    format!(
        "{}…",
        s[..cut].trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '('))
    )
}

fn same_cli(cmds: &[&str]) -> String {
    let bits = cmds.iter().map(|c| format!("<code>{}</code>", esc(c))).collect::<Vec<_>>().join(", ");
    format!(r#"<p class="same cli">Same facts from the CLI: {bits}</p>"#)
}

fn rows_of<'a>(data: &'a PageData, key: &str) -> &'a [Value] {
    data.facts.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn pick(v: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|&k| v.get(k).map(val_str).filter(|s| !s.is_empty())).unwrap_or_default()
}

fn val_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(a) => a.iter().map(val_str).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", "),
        Value::Object(_) => v.to_string(),
    }
}

fn as_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_f64().filter(|f| *f >= 0.0 && f.is_finite()).map(|f| f as u64))
}

fn qstr(query: &Map<String, Value>, key: &str) -> String { qopt(query, key).unwrap_or_default() }
fn qopt(query: &Map<String, Value>, key: &str) -> Option<String> {
    let raw = query.get(key).and_then(Value::as_str)?.trim();
    (!raw.is_empty()).then(|| raw.chars().take(64).collect())
}

#[cfg(test)]
mod tests {
    use super::{ago_words, draw_trace_row_html, h1_with_age, page_age_s};
    use crate::backing::PageData;
    use serde_json::{json, Map};

    #[test]
    fn ago_words_matches_prior_units() {
        assert_eq!(ago_words(0), "0s");
        assert_eq!(ago_words(59), "59s");
        assert_eq!(ago_words(60), "1m");
        assert_eq!(ago_words(3599), "59m");
        assert_eq!(ago_words(3600), "1h");
        assert_eq!(ago_words(86_399), "23h");
        assert_eq!(ago_words(86_400), "1d");
    }

    #[test]
    fn h1_with_age_formats_and_escapes() {
        assert_eq!(h1_with_age("Seats & <all>", "", 125), "<h1>Seats &amp; &lt;all&gt; <small>read 2m ago</small></h1>");
        assert_eq!(h1_with_age("Trace", "1h .. now", 0), "<h1>Trace <small>1h .. now; read 0s ago</small></h1>");
    }

    /// The /trace Time column is ISO from the document's microsecond `ts`, never a raw epoch: the trace document's own
    /// integer is microseconds, and a complete slice's `dur` is drawn as a duration while an instant's is "-".
    #[test]
    fn trace_row_renders_iso_time_and_a_duration_only_when_it_has_one() {
        let mk = |ph: &str, ts_us: Option<i64>, dur_us: Option<i64>| super::TraceRow {
            ts_us, dur_us, ph: ph.into(), cat: "tool".into(), name: "REPL".into(),
            seat: "s1".into(), track: "lead".into(), args: Some(json!({"tool_use_id": "toolu_1"})),
        };
        let html = draw_trace_row_html(&mk("X", Some(1_797_296_719_001_000), Some(221_000)));
        assert!(html.contains("<code>2026-12-15T01:05:19Z</code>"), "microsecond ts not ISO: {html}");
        assert!(!html.contains("<code>1797296719001000"), "raw epoch leaked into the cell text: {html}");
        assert!(html.contains("221.0ms"), "a complete slice draws its duration: {html}");
        assert!(html.contains("toolu_1"), "the row's arguments are drawn: {html}");
        let instant = draw_trace_row_html(&mk("i", Some(1_797_296_719_000_000), None));
        assert!(instant.contains("<td data-h=\"Duration\">-</td>"), "an instant has no duration: {instant}");
        let none = draw_trace_row_html(&mk("i", None, None));
        assert!(none.contains("<td class=\"id\" data-h=\"Time\"><code></code></td>"), "an unparseable time renders empty, not raw: {none}");
    }

    #[test]
    fn page_age_s_reads_facts_or_defaults_to_zero() {
        let mut facts = Map::new();
        facts.insert("age_s".into(), json!(300));
        let d = PageData { state: "ok".into(), sources: Vec::new(), facts };
        assert_eq!(page_age_s(&d), 300);
        assert_eq!(page_age_s(&PageData { state: "ok".into(), sources: Vec::new(), facts: Map::new() }), 0);
    }

    /// Each seat row's Where and Why cells are free text (a worktree path, a project), and a narrow width split them
    /// between letters. They offer breaks at their separators now; a short word is untouched.
    #[test]
    fn a_seat_rows_free_text_breaks_a_long_path_at_its_separators() {
        let long = "/srv/node-a/var/lib/project-p/builds/release-2026-12-16/crates/console/src/decisions.rs";
        let ok = || PageData::ready(vec![crate::backing::SourceReport::ready("seat records", std::path::Path::new("/state/seats"), true, 0)], Map::new());
        let seats = |row: serde_json::Value| { let mut d = ok(); d.facts.insert("records".into(), json!([row])); super::draw("seats", &d, None, &Map::new()) };
        let html = seats(json!({"seat": "seat-x", "state": "Working", "worktree": long, "reason": format!("held {long}")}));
        assert_eq!(html.matches("srv/<wbr>node-a").count(), 2, "a break in the Where cell and in Why: {html}");
        assert!(html.contains("<wbr>."), "{html}");
        assert!(!html.contains("se<wbr>"), "a plain word is not split: {html}");
        let plain = seats(json!({"seat": "seat-x", "state": "Working", "worktree": "/srv/p", "reason": "resting"}));
        assert!(plain.contains("resting") && plain.contains("/srv/p"), "{plain}");
    }

    /// The seat card carries the seat's land share: the row's `lands` text is drawn on its line, and a row with no
    /// `lands` field (no ticket decided in the window) draws none.
    #[test]
    fn a_seat_card_shows_its_land_share() {
        let ok = || PageData::ready(vec![crate::backing::SourceReport::ready("seat records", std::path::Path::new("/state/seats"), true, 0)], Map::new());
        let seats = |row: serde_json::Value| { let mut d = ok(); d.facts.insert("records".into(), json!([row])); super::draw("seats", &d, None, &Map::new()) };
        let policy = crate::land_share::Policy::SHIPPED;
        let share = crate::land_share::LandShare { landed: 3, not_landed: 5, resubmitted: 1 };
        let field = crate::land_share::card_field(Some(&share), &policy);
        let html = seats(json!({"seat": "seat-a", "state": "Working", "lands": field}));
        assert!(html.contains("lands 12h: 3 of 8 (38%)"), "{html}");
        let none = seats(json!({"seat": "seat-a", "state": "Working"}));
        assert!(!none.contains("lands 12h"), "{none}");
    }
}
