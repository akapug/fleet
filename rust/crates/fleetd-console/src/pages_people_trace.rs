//! HTML renderers for `/seats` (the unified Tuftian Agents page replacing `/roster`, `/team`, `/seats`),
//! `/trace`. Renders strictly from `PageData` with full HTML escaping, zero direct
//! filesystem reads, zero JS bloat, and owner-gated actions.

use crate::backing::PageData;
use crate::decisions::free_text;
use crate::look;
use crate::look_feed;
use crate::look_home;
use crate::look_seats::{self, Hand, Line};
use crate::navplan;
use crate::pages_b2::{kept_query, qenc};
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
const TRACE_PAGE_SIZE: usize = 20;
const TRACE_NOW_ROWS: usize = 10;

pub(crate) const TRACE_TABS: [(&str, &str); 2] = [("now", "Now"), ("rows", "Rows")];

const CAPABILITIES: &[(&str, &str)] = &[
    ("beacon", "beacon liveness"), ("health", "seat health"), ("hooks", "hooks answering"),
    ("hookpaths", "hook programs"), ("rules", "rules injected"), ("skills", "skills"),
    ("mcps", "MCPs"), ("lanes", "lanes"), ("mood", "mood"),
];

/// The eleven aligned dots shown on every agent line, in fixed order matching `seat_card::TRAITS`,
/// with `carry` labeled "Memory carry" (replacing dead autofold).
const ELEVEN_DOTS: &[(&str, &str)] = &[
    ("hooks", "hooks"),
    ("rules", "rules"),
    ("skills", "skills"),
    ("mcps", "MCPs"),
    ("carry", "Memory carry"),
    ("project", "project"),
    ("face", "face"),
    ("name", "name"),
    ("cred_home", "cred home"),
    ("waiter", "waiter"),
    ("harness", "program version"),
];

const SEAT_TONES: &[(&str, &str)] = &[
    ("Working", "ok"), ("Listening", "ok"), (look_seats::STARTING, ""), ("Paused", ""), ("Unattended", "warn"), ("Asleep", ""),
    ("Unknown", "warn"), ("Gone", "warn"), ("Cut off", "bad"), ("Crashed", "bad"), ("Archived", ""), ("Retired", ""), ("Parked", ""),
];

/// The Agents page's sections: who is up, every agent, and how each is set up. The menu's Agents row
/// (crate::navplan::ROWS) draws them, followed by the other pages it holds.
pub(crate) const TABS: [(&str, &str); 3] = [("now", "Now"), ("all", "All agents"), ("setup", "Setup")];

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

/// Dispatch entry for `roster`, `team`, `seats`, and `trace`.
pub(crate) fn draw(page_key: &str, data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    if matches!(page_key, "seats" | "roster" | "team") {
        let zone = fleetd_infra::time::Zone::local();
        let reads = SeatsReads { tasks: &|| Err(crate::home_work::TASKS_NOT_BOUND.to_owned()), lane: &|_| Value::Null, places: &Ok(Map::new()), starting: &|_| false };
        return draw_seats_page(data, Hand { door, can_dm: false, can_picture: false, signed_in: false, missing: None }, query, &zone, &reads);
    }
    let title = match page_key { "trace" => "Trace", _ => page_key };
    let age_s = page_age_s(data);
    let mut out = format!(r#"<section class="panel" data-view="{}">"#, esc(page_key));
    if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
        if page_key == "trace" {
            let (strip, on) = trace_head(query);
            let _ = write!(out, r#"{}{}</section>"#, strip, look::sheet(on, &format!(r#"<p class="notice warn"><span class="pill warn">UNKNOWN</span> {}</p>"#, esc(why))));
            return out;
        }
        let _ = write!(out, r#"<h1>{} <small>read {} ago</small> <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}</p></section>"#, esc(title), ago_words(age_s), esc(why));
        return out;
    }
    if page_key == "trace" {
        draw_trace(data, query, age_s, &mut out);
    }
    out.push_str("</section>");
    out
}

/// What the Agents page reads besides the seat records, each only by the tab that shows it: the open task rows, and the
/// owner's private lane with one agent.
pub(crate) struct SeatsReads<'a> {
    pub tasks: &'a dyn Fn() -> Result<Vec<Value>, String>,
    pub lane: &'a dyn Fn(&str) -> Value,
    /// Each agent's free helper places as the board that shares out helpers has them ([`crate::live::free_places`]), or why
    /// that board did not read. Never a reading a draw waits for.
    pub places: &'a Result<Map<String, Value>, String>,
    /// Whether he started this agent a moment ago ([`crate::decisions::DecisionStore::starting`]).
    pub starting: &'a dyn Fn(&str) -> bool,
}

/// The Agents page at `/seats` (`hand.can_dm` is gated on `console.write_routes` + signed-in owner).
pub(crate) fn draw_seats_page(
    data: &PageData,
    hand: Hand<'_>,
    query: &Map<String, Value>,
    zone: &fleetd_infra::time::Zone,
    reads: &SeatsReads<'_>,
) -> String {
    let age_s = page_age_s(data);
    // A filter or a group belongs to the full list, so an address that names one opens it.
    let mut shown = query.clone();
    if qopt(query, "tab").is_none() && ["state", "project", "group", "q", "all", "page"].iter().any(|k| qopt(query, k).is_some()) {
        shown.insert("tab".into(), "all".into());
    }
    let on = look::tab_on(&TABS, &shown);
    let one = qstr(query, "seat");
    let mut out = format!(r#"<section class="panel" data-view="seats">{}"#, crate::navplan::strip_on("seats", crate::navplan::Here { route: "/seats", on: one.is_empty().then_some(on), keep: "" }, true));
    if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
        let _ = write!(out, r#"<p class="notice warn"><span class="pill warn">not read</span> {} <small>read {} ago</small></p></section>"#, esc(why), ago_words(age_s));
        return out;
    }
    let now_s = now_unix_s();
    let mut all_rows: Vec<AgentRow<'_>> = rows_of(data, "records").iter().map(|r| parse_agent_row(data, r, now_s, zone)).collect();
    let mut body = String::new();
    for r in &mut all_rows {
        // The mark tells the press's script to read the page again (assets/console_press.js).
        if st_in(&r.state, &["asleep", "saved only", "gone", "unknown"]) && (reads.starting)(&r.seat) {
            (r.state, r.reason, r.held) = (look_seats::STARTING.to_owned(), String::new(), false);
            let _ = write!(body, r#"<i hidden data-starting="{}"></i>"#, esc(&r.seat));
        }
    }
    if has_notary_altered(data, &all_rows) {
        body.push_str(r#"<p class="notice warn">A signing log reads <span class="pill bad">ALTERED</span> <a href="/signing">Which one</a></p>"#);
    }
    if let Some(why) = hand.missing { let _ = write!(body, r#"<p class="notice warn">{}</p>"#, esc(why)); }
    if !one.is_empty() {
        match all_rows.iter().find(|r| r.seat == one) {
            Some(r) => {
                draw_one(r, hand, zone, reads, now_s, &mut body);
                body.push_str(&look_seats::more(&r.seat, &r.state, r.held || r.can == "resting", hand, query));
            }
            None => { let _ = write!(body, r#"<p>No agent named {}. <a href="/seats?tab=all">All agents</a></p>"#, esc(&one)); }
        }
    } else if on == "now" {
        draw_now(&all_rows, hand, zone, reads, (now_s, age_s), &mut body);
        draw_daily_check(data, zone, now_s, &mut body);
    } else {
        draw_agents(data, all_rows, hand, query, zone, (on == "setup", age_s), &mut body);
    }
    if !hand.signed_in {
        body.push_str(r#"<p class="sub">This page only reads until you sign in.</p>"#);
    }
    out.push_str(&look::sheet(if one.is_empty() { on } else { "agent" }, &body));
    out.push_str("</section>");
    out
}

pub(crate) fn norm_dot(s: &str) -> &'static str {
    match s { "ok" => "ok", "warn" => "warn", "bad" => "bad", _ => "unknown" }
}

pub(crate) fn verdict_dot(v: &str) -> &'static str {
    match v.trim().to_ascii_lowercase().as_str() {
        "covered" | "trusted" | "ok" | "healthy" | "folded" | "under" | "done" | "n/a" | "green" | "delivered" | "full" => "ok",
        "partial" | "waking" | "busy" | "cooling" | "waiting" | "resting" | "yellow" | "amber" | "degraded" => "warn",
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
pub(crate) fn is_down_intent(st: &str) -> bool { st_in(st, &["paused", "unattended", "asleep", "retired", "parked", "archived"]) }
fn is_inactive(st: &str) -> bool { st_in(st, &["asleep", "paused", "parked", "unattended", "saved only", "retired", "archived", "gone"]) }
pub(crate) fn is_trouble(st: &str) -> bool { st_in(st, &["unknown", "gone", "cut off", "crashed"]) }
pub(crate) fn is_proven_down(st: &str) -> bool { st_in(st, &["cut off", "crashed"]) }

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
        0 => "calls to fleet got no answer".into(),
        1 => "1 call to fleet got no answer".into(),
        _ => format!("{n} calls to fleet got no answer"),
    }
}

fn runtime_hooks_phrase(reading: &str) -> String {
    let trimmed = reading.trim();
    if let Some(n) = trimmed.split_whitespace().next().and_then(|w| w.parse::<u64>().ok()) {
        if trimmed.contains("unanswered") {
            return unanswered_count_phrase(n);
        }
    }
    unanswered_count_phrase(0)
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

/// An agent whose state did not read. It is neither living nor healthy nor in need: it is counted as not read.
fn is_unread(st: &str) -> bool { st.trim().is_empty() || st_in(st, &["unknown"]) }

/// How many of its sensors did not read, as its row says it.
fn unread_sensors(r: &AgentRow<'_>) -> usize {
    let read_in = |dots: &[DotReading], key: &str| dots.iter().any(|d| d.key == key && d.dot != "unknown");
    r.caps.iter().filter(|c| c.dot == "unknown" && !read_in(&r.eleven, c.key)).count()
        + r.eleven.iter().filter(|d| d.dot == "unknown" && d.key != "carry")
            .filter(|d| !matches!(d.key, "hooks" | "rules" | "skills" | "mcps") || read_in(&r.caps, d.key)).count()
}

fn needs_attention(r: &AgentRow<'_>) -> bool {
    if is_unread(&r.state) {
        return false;
    }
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

struct TeamAgent {
    label: String,
    /// What it does was read, so the label is more than its id.
    named: bool,
    kind: String,
    age_s: u64,
    workflow: String,
}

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
    /// Commits the seat's folder is behind main; `Some(None)` unread, `None` for a seat that is not living.
    behind: Option<Option<i64>>,
    held: bool,
    /// It rests for pace: held from work, but it answers what is asked of it.
    answers: bool,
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

fn extract_trait_dot(r: &Value, key: &'static str, label: &'static str, caps: &[DotReading], withheld: bool) -> DotReading {
    if let Some(t) = r.get("traits").and_then(|t| t.get(key)).and_then(Value::as_object) {
        let color = t.get("color").and_then(Value::as_str).unwrap_or("unknown");
        let dot = verdict_dot(color);
        let fallback = match dot {
            "ok" => "ok",
            "warn" | "bad" if withheld => crate::signed::SIGN_IN,
            _ => "not read",
        };
        let detail = opt_str(t, "detail")
            .or_else(|| opt_str(t, "status"))
            .unwrap_or(fallback)
            .to_owned();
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
        named: !pick(v, &["task", "title"]).is_empty(),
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
    let state = state_of(r);
    let reason = pick(r, &["reason", "why"]);
    let down = owes_no_reading(&state);
    let idle = down || st_in(&state, &["listening"]);
    let withheld = crate::signed::withheld(data);

    let caps: Vec<DotReading> = CAPABILITIES.iter().map(|&(k, lab)| extract_cap_dot(r, k, lab)).collect();
    let eleven: Vec<DotReading> = ELEVEN_DOTS.iter().map(|&(k, lab)| extract_trait_dot(r, k, lab, &caps, withheld)).collect();

    let last_age = r.get("last_turn_age").and_then(as_u64)
        .or_else(|| r.get("age_s").and_then(as_u64))
        .or_else(|| r.get("updated").and_then(epoch_secs).map(|t| age_since(now_s, t)));
    let (last_raw, last_why) = (pick(r, &["last_turn"]), pick(r, &["last_turn_why"]));
    let last_str = if let Some(a) = last_age { format!("{} ago", ago_words(a)) }
        else if !last_raw.is_empty() { last_raw }
        else if down && last_why.is_empty() { state.to_ascii_lowercase() }
        else { "-".into() };
    let last_stale = r.get("last_turn_stale").and_then(Value::as_bool)
        .unwrap_or_else(|| last_age.is_some_and(|a| a > STALE_TURN_S) && !idle);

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
    let held = fleetd_seats::wake::rest::is_phrase(&reason);
    let answers = fleetd_seats::wake::rest::says_answers(&reason);
    let (spark, _) = spark_from_record(r, last_age);

    // 3-second problem phrase (colour ONLY for what needs the owner's action — sleeping/parked/paused are calm states!).
    let inactive = is_inactive(&state);
    let carry_dot = eleven.iter().find(|d| d.key == "carry");
    let cred_dot = eleven.iter().find(|d| d.key == "cred_home");
    let hooks_dot = eleven.iter().find(|d| d.key == "hooks");
    let harness_dot = eleven.iter().find(|d| d.key == "harness");
    let hooks_cap = caps.iter().find(|d| d.key == "hooks");
    let unanswered_hooks = extract_unanswered_hooks(r, hooks_cap);
    let beacon_cap = caps.iter().find(|d| d.key == "beacon");
    let health_cap = caps.iter().find(|d| d.key == "health");
    let needs_signin = cred_dot.is_some_and(|d| d.dot == "bad" && d.reading.starts_with(fleetd_seats::health::NEEDS_SIGNIN))
        || health_cap.is_some_and(|d| d.dot == "bad" && d.reading.contains(fleetd_seats::health::NEEDS_SIGNIN));
    let problem = if inactive {
        if matches!(can.as_str(), "walled" | "refused") {
            let until = can_end.map_or_else(String::new, |t| format!(" until {}", local_clock(t, zone)));
            Some(("warn", format!("walled{until}")))
        } else if (can == "resting" || held) && !answers {
            Some(("warn", "held".to_owned()))
        } else {
            None
        }
    } else if needs_signin {
        Some(("bad", fleetd_seats::health::NEEDS_SIGNIN.to_owned()))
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
        behind: r.get("behind").map(Value::as_i64),
        held,
        answers,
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

fn seats_href(tab: &str, group: &str, state: &str, project: &str, q: &str, all: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !group.is_empty() && group != "none" { parts.push(format!("group={}", qenc(group))); }
    if !state.is_empty() { parts.push(format!("state={}", qenc(state))); }
    if !project.is_empty() { parts.push(format!("project={}", qenc(project))); }
    if !q.is_empty() { parts.push(format!("q={}", qenc(q))); }
    if all { parts.push("all=1".to_owned()); }
    if tab == "setup" || parts.is_empty() { parts.push(format!("tab={tab}")); }
    format!("?{}", parts.join("&"))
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

/// Why an agent that should be up needs the owner, when it does.
fn stuck_why(r: &AgentRow<'_>, zone: &fleetd_infra::time::Zone) -> Option<String> {
    // What this box cannot see of a seat on another computer is no trouble of the seat's.
    if r.state == fleetd_seats::state::ELSEWHERE {
        return None;
    }
    if is_proven_down(&r.state) {
        return Some(if r.reason.is_empty() { r.state.to_ascii_lowercase() } else { format!("{}: {}", r.state.to_ascii_lowercase(), clip(&r.reason, 80)) });
    }
    if let Some(health) = r.caps.iter().find(|c| c.key == "health" && c.dot == "bad") {
        return Some(clip(&health.reading, 100));
    }
    if let Some(cred) = r.eleven.iter().find(|d| d.key == "cred_home" && d.dot == "bad" && d.reading.starts_with(fleetd_seats::health::NEEDS_SIGNIN)) {
        return Some(clip(&cred.reading, 100));
    }
    matches!(r.can.as_str(), "walled" | "refused").then(|| {
        let until = r.can_end.map_or_else(String::new, |t| format!(" until {}", local_clock(t, zone)));
        format!("{}{until}", r.can)
    })
}

/// The open tasks in one agent's name, those under way first, then by priority, then the newest.
fn tasks_of<'t>(rows: &'t [Value], seat: &str) -> Vec<(&'t Value, bool)> {
    let word = |r: &'t Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
    let mut own: Vec<(&Value, bool)> = rows.iter().filter(|r| word(r, "owner") == seat)
        .map(|r| (r, matches!(word(r, "state"), "in_progress" | "active" | "doing"))).collect();
    own.sort_by_key(|&(r, active)| {
        let priority = word(r, "priority");
        (!active, if priority.is_empty() { "P9" } else { priority }, std::cmp::Reverse(word(r, "ts")))
    });
    own
}

fn task_link(row: &Value) -> String {
    let id = pick(row, &["id"]);
    format!(r#"<a href="/work?q={}">{}</a> {}"#, qenc(&id), esc(&id), esc(&clip(&pick(row, &["title"]), 110)))
}

/// The work under way (its newest helper's task, else its own first task) and whether any is named.
fn doing_now(r: &AgentRow<'_>, tasks: &Result<Vec<Value>, String>) -> (String, bool) {
    let newest = r.ordinary.iter().chain(r.swarms.values().flatten()).filter(|a| a.named).min_by_key(|a| a.age_s);
    if let Some(helper) = newest {
        return (format!("{} <small>helper</small>", esc(&clip(&helper.label, 110))), true);
    }
    let helpers = match r.ordinary.len() + r.swarms.values().map(Vec::len).sum::<usize>() {
        0 => None,
        1 => Some("a helper at work, its task not named".to_owned()),
        n => Some(format!("{n} helpers at work, their tasks not named")),
    };
    match tasks {
        Ok(rows) => match tasks_of(rows, &r.seat).first() {
            Some((row, true)) => (task_link(row), true),
            _ => (helpers.unwrap_or_else(|| "no task under way".into()), false),
        },
        Err(why) => (helpers.unwrap_or_else(|| format!("tasks not read: {}", esc(why))), false),
    }
}

/// What one agent's row says of its free helper places.
fn places_of(r: &AgentRow<'_>, read: &Result<Map<String, Value>, String>, now_s: f64, zone: &fleetd_infra::time::Zone) -> Option<look_seats::Places> {
    match read {
        Ok(all) => look_seats::places(all.get(&r.seat)?, r.running, now_s, zone),
        Err(why) => Some(look_seats::Places { said: String::new(), warn: false, more: format!("free places not read: {why}") }),
    }
}

fn agent_line<'a>(r: &'a AgentRow<'_>, doing: (String, bool), zone: &fleetd_infra::time::Zone) -> Line<'a> {
    Line {
        seat: &r.seat,
        face: &r.face,
        state: if r.state.is_empty() { "state not read" } else { &r.state },
        stuck: stuck_why(r, zone),
        rest: if r.answers { reason_html(&r.reason, usize::MAX) } else { String::new() },
        // The seat rule's reason for a guest is "runs on <computer>; <what wakes it>; <when it was heard>": the whole of
        // it is the seat's state note, so the page names the computer and not only the beat.
        heard: if r.state == fleetd_seats::state::ELSEWHERE { r.reason.clone() } else { String::new() },
        doing,
        said: r.raw.get("said").unwrap_or(&Value::Null),
        helpers: match (r.running, r.cap) {
            (Some(run), Some(cap)) => helpers_of(run, cap),
            (Some(run), None) => run.to_string(),
            _ => r.kids.map_or_else(|| "not read".into(), |n| n.to_string()),
        },
        places: None,
        model: &r.model,
        last: if r.last_str == "-" { "not read".into() } else { r.last_str.clone() },
        held: r.held || r.can == "resting",
        mood: mood_face_cell(r.raw, false, false),
    }
}

/// Helpers running against the seat's limit; a limit that is passed is said as one.
fn helpers_of(run: u64, cap: u64) -> String {
    if run > cap { format!("{run}, limit {cap}") } else { format!("{run} of {cap}") }
}

/// The daily compaction check in one line. A state it does not know, or a check past its time, reads unknown or late.
fn draw_daily_check(data: &PageData, zone: &fleetd_infra::time::Zone, now_s: f64, out: &mut String) {
    let Some(check) = data.facts.get("compaction_check").and_then(Value::as_object) else { return };
    let num = |k: &str| check.get(k).and_then(Value::as_f64);
    let (class, word) = match opt_str(check, "state") {
        Some("good") => ("good", "passed"),
        Some("partly") => ("warn", "partly"),
        Some("bad") => ("bad", "failed"),
        _ => ("warn", "unknown"),
    };
    let late = num("late_after").is_some_and(|by| now_s > by);
    let agents: Vec<&str> = check.get("agents").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let missing = if data.facts.contains_key("hidden") { "sign in to read it" } else { "counts not read" };
    let _ = write!(
        out,
        r#"<p class="sub">Daily memory check{}: {}{} {}.{}</p>"#,
        num("at").map_or_else(String::new, |at| format!(", {}", local_time_html(at as i64, zone))),
        if late { pill("bad", "late") + " " } else { String::new() },
        pill(class, word),
        esc(opt_str(check, "line").unwrap_or(missing)),
        if agents.is_empty() { String::new() } else { format!(" Look at: {}.", esc(&agents.join(", "))) },
    );
}

/// The Now tab: one sentence, then every agent that is up, whoever is stuck first; the others are one line.
fn draw_now(all: &[AgentRow<'_>], hand: Hand<'_>, zone: &fleetd_infra::time::Zone, reads: &SeatsReads<'_>, (now_s, age_s): (f64, u64), out: &mut String) {
    let mut up: Vec<&AgentRow<'_>> = all.iter().filter(|r| !is_inactive(&r.state) && !is_unread(&r.state)).collect();
    let tasks = if up.is_empty() || !hand.signed_in { Ok(Vec::new()) } else { (reads.tasks)() };
    up.sort_by_key(|r| (stuck_why(r, zone).is_none(), seat_order(&r.state), r.raw.get("last_turn_age").and_then(as_u64).unwrap_or(u64::MAX), r.seat.clone()));
    let lines: Vec<Line<'_>> = up.iter().map(|r| Line { places: places_of(r, reads.places, now_s, zone), ..agent_line(r, doing_now(r, &tasks), zone) }).collect();
    let count = |state: &str| up.iter().filter(|r| st_in(&r.state, &[state])).count();
    let working = up.iter().filter(|r| says_working(&r.state)).count();
    let stuck = lines.iter().filter(|l| l.stuck.is_some()).count();
    let blind = up.iter().filter(|r| r.caps.iter().any(|c| c.key == "health" && c.dot == "unknown")).count();
    let _ = write!(
        out,
        r#"<p class="lead"><b>{}</b> and {}. {}.{} <small>read {} ago</small></p>"#,
        look_seats::counted(working, "agent", "agents", "working"),
        look_seats::counted(count("listening"), "", "", "listening"),
        if stuck > 0 { format!(r#"<b class="bad">{}</b>"#, look_seats::counted(stuck, "", "", "stuck")) } else { "None is known to be stuck".into() },
        if blind > 0 { format!(" The stuck sensor did not read for {blind}.") } else { String::new() },
        ago_words(age_s),
    );
    out.push_str(&look_seats::now_rows(&lines, now_s, hand));
    let mut rest: BTreeMap<String, usize> = BTreeMap::new();
    for r in all.iter().filter(|r| is_inactive(&r.state) && !is_left_out(&r.state)) { *rest.entry(r.state.clone()).or_insert(0) += 1; }
    let mut folds: Vec<String> = rest.iter().map(|(st, n)| look_seats::folded(*n, &st.to_ascii_lowercase(), &seats_href("all", "", st, "", "", false), "")).collect();
    let unread = all.iter().filter(|r| is_unread(&r.state)).count();
    if unread > 0 { folds.push(look_seats::folded(unread, "not read", &seats_href("all", "", "Unknown", "", "", false), "(whether they run could not be told)")); }
    let gone = all.iter().filter(|r| is_left_out(&r.state)).count();
    if gone > 0 { folds.push(look_seats::folded(gone, "archived, gone or retired", &seats_href("all", "", "", "", "", true), "")); }
    if !folds.is_empty() { let _ = write!(out, r#"<p class="sub">Not listed: {}</p>"#, folds.join(" · ")); }
}

/// What the chat room's side column says of `seats`, as the Now tab has it: `{seat: {state, tone, stuck, doing, said}}`, where
/// `doing` is drawn HTML and the rest is text.
pub(crate) fn doing_of(data: &PageData, seats: &BTreeSet<String>, tasks: &Result<Vec<Value>, String>, zone: &fleetd_infra::time::Zone) -> Value {
    let now_s = now_unix_s();
    let rows: Vec<AgentRow<'_>> = rows_of(data, "records").iter().filter(|r| seats.contains(&pick(r, &["seat"])))
        .map(|r| parse_agent_row(data, r, now_s, zone)).collect();
    rows.iter().map(|r| {
        let line = agent_line(r, doing_now(r, tasks), zone);
        let (tone, stuck) = match &line.stuck {
            Some(why) => ("bad", format!("Stuck: {why}")),
            None => (if st_in(&r.state, &["working"]) { "ok" } else { "" }, String::new()),
        };
        let (said, age, own) = look_seats::words(line.said, line.face, now_s, 140);
        let said = if own { format!("\u{201c}{said}\u{201d} {age}") } else { String::new() };
        // A turn that has written nothing for ten minutes is still work, and says so.
        let state = match (tone, r.raw.get("last_turn_age").and_then(as_u64)) {
            ("ok", Some(age)) if age >= 600 => format!("{}, nothing written for {}", line.state, line.last.trim_end_matches(" ago")),
            ("ok", _) => line.state.to_owned(),
            _ if !line.heard.is_empty() => format!("{}, {}", line.state, line.heard),
            _ => format!("{}, last turn {}", line.state, line.last),
        };
        (r.seat.clone(), serde_json::json!({"state": state, "tone": tone, "stuck": stuck, "doing": line.doing.0, "said": said}))
    }).collect::<Map<String, Value>>().into()
}

/// One agent's page (`?seat=NAME`).
fn draw_one(r: &AgentRow<'_>, hand: Hand<'_>, zone: &fleetd_infra::time::Zone, reads: &SeatsReads<'_>, now_s: f64, out: &mut String) {
    let mut work = String::new();
    if !hand.signed_in { work.push_str(r#"<p class="sub">Hidden until you sign in.</p>"#); } else { match (reads.tasks)() {
        Ok(rows) => {
            let own = tasks_of(&rows, &r.seat);
            let active: Vec<_> = own.iter().filter(|(_, active)| *active).take(4).collect();
            for (row, _) in &active { let _ = write!(work, "<p>{}</p>", task_link(row)); }
            let (none, open) = (active.is_empty(), own.len() - active.len());
            if none || open > 0 {
                let _ = write!(work, r#"<p class="sub">{}{}</p>"#, if none { "No task under way. " } else { "" }, if open > 0 { format!("{open} more open in its name.") } else { String::new() });
            }
        }
        Err(why) => { let _ = write!(work, r#"<p class="sub">Tasks not read: {}</p>"#, esc(&why)); }
    } }
    draw_helpers(r, false, None, &mut work);
    let nothing = (BTreeSet::new(), BTreeMap::new());
    let ctx = AgentDrawCtx { active_cols: &[], hand, compact_ok_dots: false, zone, setup: true, grouped_dots: &nothing.0, grouped_whys: &nothing.1, grouped_reasons: &nothing.1 };
    let mut setup = String::new();
    draw_not_right(r, &mut setup);
    draw_agent_body(r, &ctx, &mut setup);
    let lane = if hand.can_dm { (reads.lane)(&r.seat) } else { Value::Null };
    let line = Line { places: places_of(r, reads.places, now_s, zone), ..agent_line(r, (String::new(), false), zone) };
    out.push_str(&look_seats::pane(&line, &work, &lane, &setup, now_s, hand));
}

/// The full list: every agent under the filters, or with `setup` the same rows with their eleven dots and the legend.
fn draw_agents(
    data: &PageData,
    all_rows: Vec<AgentRow<'_>>,
    hand: Hand<'_>,
    query: &Map<String, Value>,
    zone: &fleetd_infra::time::Zone,
    (setup, age_s): (bool, u64),
    out: &mut String,
) {
    let tab = if setup { "setup" } else { "all" };

    let mut state_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut project_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut left_out: Vec<&AgentRow<'_>> = Vec::new();
    let (mut living_total, mut unread_total) = (0usize, 0usize);
    for r in &all_rows {
        let st_key = if r.state.is_empty() { "Unknown".into() } else { r.state.clone() };
        *state_counts.entry(st_key).or_insert(0) += 1;
        if is_left_out(&r.state) {
            left_out.push(r);
        } else {
            if is_unread(&r.state) { unread_total += 1; } else { living_total += 1; }
            let pk = if r.project.is_empty() { NO_PROJECT.into() } else { r.project.clone() };
            *project_counts.entry(pk).or_insert(0) += 1;
        }
    }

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

    // An agent whose state did not read comes last: nothing below is known of it. Then worst first: active actionable faults first (red Memory carry, then other active red problems, then active
    // core faults), followed by active healthy agents, then calm sleeping/parked/paused agents.
    let active_carry_bad = |r: &AgentRow<'_>| !is_inactive(&r.state) && r.eleven.iter().any(|d| d.key == "carry" && d.dot == "bad");
    let prob_rank = |r: &AgentRow<'_>| match r.problem { Some(("bad", _)) => 0u8, Some(("warn", _)) => 1, _ => 2 };
    let bad_count = |r: &AgentRow<'_>| r.eleven.iter().filter(|d| d.dot == "bad").count() + r.caps.iter().filter(|d| d.dot == "bad").count();
    let unk_count = |r: &AgentRow<'_>| r.eleven.iter().filter(|d| d.dot == "unknown").count() + r.caps.iter().filter(|d| d.dot == "unknown").count();
    shown.sort_by(|a, b| {
        is_unread(&a.state).cmp(&is_unread(&b.state))
            .then_with(|| (!active_carry_bad(a)).cmp(&(!active_carry_bad(b))))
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
        for d in &r.eleven {
            if d.dot == "unknown" {
                let e = unread_by_dot.entry(d.label).or_insert_with(|| (0, d.reading.clone()));
                e.0 += 1;
            }
        }
        if r.agents_why.is_some() { helpers_unread += 1; }
        if needs_attention(r) { need_attention += 1; }
        if unread_sensors(r) > 0 { with_unread += 1; }
    }
    let healthy = shown.iter().filter(|r| !is_unread(&r.state) && !needs_attention(r)).count();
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
        "{living_total} living agent{}, {} archived, gone or retired{}",
        if living_total == 1 { "" } else { "s" },
        left_out.len(),
        if unread_total > 0 { format!(", {unread_total} not read") } else { String::new() },
    );
    let _ = write!(out, r#"<p class="lead">{sub}. <small>read {} ago</small></p>"#, ago_words(age_s));
    if data.state == "unknown" && all_rows.is_empty() {
        let why = data.sources.iter().find_map(|s| s.why.as_deref()).unwrap_or("backing store not found");
        let _ = write!(out, r#"<p class="notice warn">{} {}</p>"#, pill("warn", "UNKNOWN"), esc(why));
    }

    // Compact stats + once-only "not read" explanation + uniform banner.
    if setup { let _ = write!(
        out,
        r#"<p class="stats"><b>{} shown</b> &middot; <b class="ok">{healthy} healthy</b> &middot; <b class="warn">{partial} need attention</b> &middot; <b>{with_unread} with unread sensors</b></p>"#,
        shown.len(),
    ); }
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

    // Controls: one line that says what is chosen and opens the order, state and project filters, with the search
    // beside it.
    const ORDERS: [(&str, &str); 4] = [("none", "Worst first"), ("project", "By project"), ("state", "By state"), ("family", "By family")];
    let _ = write!(
        out,
        r#"<div class="ag-bar"><details class="ag-filt"><summary>{} · {} · {}</summary><div class="chips">"#,
        esc(&if state_filter.is_empty() { format!("{} {}", if show_all { "With archived" } else { "Not archived" }, living_total + unread_total + if show_all { left_out.len() } else { 0 }) } else { state_filter.clone() }),
        esc(if proj_filter.is_empty() { "all projects" } else { &proj_filter }),
        ORDERS.iter().find(|(k, _)| *k == group_by).map_or("", |(_, l)| l).to_ascii_lowercase(),
    );
    for (gk, gl) in ORDERS {
        out.push_str(&chip(group_by == gk, &seats_href(tab, gk, &state_filter, &proj_filter, &search_q, show_all), gl));
    }
    out.push_str("</div>");

    // State chips with counts (?state=Asleep keeps working!)
    out.push_str(r#"<div class="chips">"#);
    out.push_str(&chip(state_filter.is_empty(), &seats_href(tab, group_by, "", &proj_filter, &search_q, show_all), &format!("Not archived {}", living_total + unread_total)));
    let mut state_order_keys: Vec<String> = SEAT_TONES.iter().filter(|&&(n, _)| state_counts.contains_key(n)).map(|&(n, _)| n.to_owned()).collect();
    for k in state_counts.keys() { if !state_order_keys.contains(k) { state_order_keys.push(k.clone()); } }
    for st_name in &state_order_keys {
        let n = state_counts.get(st_name).copied().unwrap_or(0);
        out.push_str(&chip(
            state_filter.eq_ignore_ascii_case(st_name),
            &seats_href(tab, group_by, st_name, &proj_filter, &search_q, show_all),
            &format!("{st_name} {n}"),
        ));
    }
    if !left_out.is_empty() {
        out.push_str(&chip(show_all, &seats_href(tab, group_by, "", &proj_filter, &search_q, !show_all), if show_all { "Hide archived" } else { "Show all" }));
    }
    out.push_str("</div>");

    // Project chips when > 1 project
    if project_counts.len() > 1 || !proj_filter.is_empty() {
        out.push_str(r#"<div class="chips">"#);
        out.push_str(&chip(proj_filter.is_empty(), &seats_href(tab, group_by, &state_filter, "", &search_q, show_all), "All projects"));
        for (pk, n) in &project_counts {
            out.push_str(&chip(
                proj_filter.eq_ignore_ascii_case(pk),
                &seats_href(tab, group_by, &state_filter, pk, &search_q, show_all),
                &format!("{pk} {n}"),
            ));
        }
        out.push_str("</div>");
    }
    out.push_str("</details>");
    let _ = write!(
        out,
        r#"<form class="ag-find" method="get" action="/seats"><input type="hidden" name="tab" value="{tab}">{}{}{}{}<input name="q" value="{}" placeholder="Filter agents" aria-label="Filter agents"><button type="submit" class="pill">Find</button></form></div>"#,
        if group_by != "none" { format!(r#"<input type="hidden" name="group" value="{}">"#, esc(group_by)) } else { String::new() },
        if !state_filter.is_empty() { format!(r#"<input type="hidden" name="state" value="{}">"#, esc(&state_filter)) } else { String::new() },
        if !proj_filter.is_empty() { format!(r#"<input type="hidden" name="project" value="{}">"#, esc(&proj_filter)) } else { String::new() },
        if show_all { r#"<input type="hidden" name="all" value="1">"# } else { "" },
        esc(&search_q),
    );

    if shown.is_empty() {
        out.push_str(r#"<p class="sub">No matching agents.</p>"#);
    } else {
        let size = if setup { 24 } else { 30 };
        let total_shown = shown.len();
        let page_rows: Vec<&AgentRow<'_>> = if total_shown > 60 {
            let max_page = total_shown.saturating_sub(1) / size;
            let page = qstr(query, "page").parse::<usize>().unwrap_or(0).min(max_page);
            let start = page * size;
            let end = ((page + 1) * size).min(total_shown);
            let base = seats_href(tab, group_by, &state_filter, &proj_filter, &search_q, show_all);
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
        let _ = write!(out, r#"<div class="ag-list ag-c{ncol} ag-m{md_col}{}"><div class="agh"><span class="mf" title="Mood"></span><span>Agent</span><span>State &amp; now</span><span class="sp">24h</span><span>Helpers</span>"#, if setup { "" } else if hand.signed_in { " ag-said" } else { " ag-hid" });
        for &(col_key, col_label, _) in &active_cols {
            let hide = if matches!(col_key, "family" | "window") { r#" class="m""# } else { "" };
            let _ = write!(out, r#"<span data-col="{col_key}"{hide}>{}</span>"#, esc(col_label));
        }
        if setup {
            out.push_str(r#"<span>Last</span><span>Not all right</span></div>"#);
        } else {
            let _ = write!(out, "<span>Last</span><span>{}</span></div>", if hand.signed_in { "Last words" } else { "" });
        }

        // Group rows if requested, else flat worst-first list.
        let shown_len_compact = page_rows.len() > 15;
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
        // The same for a Setup row's "why" words ("taking a turn right now" on most rows).
        let mut grouped_reasons: BTreeMap<String, usize> = BTreeMap::new();
        if shown_len_compact {
            // A rest keeps its own words on its row: its times are drawn there (`reason_html`).
            for r in page_rows.iter().filter(|r| setup && !r.reason.is_empty() && crate::seat_rest::plain(&r.reason).is_none()) {
                *grouped_reasons.entry(clip(&r.reason, 48)).or_insert(0) += 1;
            }
            grouped_reasons.retain(|_, n| *n >= 2);
            let mut dot_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
            for r in &page_rows {
                // The dots this compact row would print, in draw order (the same choices draw_agent_item makes).
                // Compact rows group by what they DISPLAY (the clipped reading): readings that differ only past
                // the clip (e.g. nine harness-behind warnings whose tail names each seat) show the same text.
                let mut row_keys: BTreeSet<(String, String)> = BTreeSet::new();
                let cap_of = |d: &DotReading| if d.label == "Memory carry" { if d.dot == "ok" { 56 } else { 64 } } else { 54 };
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
            hand,
            setup,
            compact_ok_dots: shown_len_compact,
            zone,
            grouped_dots: &grouped_dots,
            grouped_whys: &grouped_whys,
            grouped_reasons: &grouped_reasons,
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
                draw_agent_item(r, &ctx, out);
            }
        }
        out.push_str("</div>");
        // Unread is not "up to date": said once for the list, never on each row (the Setup tab is the dots).
        let unread_folders = if setup { 0 } else { page_rows.iter().filter(|r| r.behind == Some(None)).count() };
        if unread_folders > 0 {
            let _ = write!(out, r#"<p class="sub">Behind main not read for {unread_folders} agent folder{}.</p>"#, if unread_folders == 1 { "" } else { "s" });
        }
        // Each repeated compact-row text, once for the whole list, with how many rows carry it.
        let mut once: Vec<(String, usize)> = Vec::new();
        if shown_len_compact {
            for (why, n) in &grouped_whys {
                if *n >= 2 || is_grouped_agents_why(why) {
                    once.push((format!("agents not read: {why}"), *n));
                }
            }
            let stale_hooks = if !setup { 0 } else { page_rows.iter().filter(|r| r.eleven.iter().any(|d| d.key == "hooks" && d.dot != "ok" && d.reading.contains("hook record past stale window"))).count() };
            if stale_hooks > 0 { once.push(("hooks answering: hook record past stale window (age on each row's hooks dot)".to_owned(), stale_hooks)); }
            for ((label, reading), n) in grouped_counts.iter().filter(|_| setup) {
                if label == "hooks answering" && reading.contains("hook record past stale window") { continue; }
                once.push((format!("{label}: {reading}"), *n));
            }
        }
        once.extend(grouped_reasons.iter().map(|(reason, n)| (format!("why: {reason}"), *n)));
        let fold = once.len() > 3;
        if fold { let _ = write!(out, r#"<details class="ag-folded"><summary>{} reasons said once for many rows</summary>"#, once.len()); }
        for (text, n) in once {
            let _ = write!(out, r#"<p class="sub ag-grouped">{} <small>({n} row{})</small></p>"#, esc(&text), if n == 1 { "" } else { "s" });
        }
        if fold { out.push_str("</details>"); }
    }

    // Legend explaining marks + 11-dot order.
    if setup { out.push_str(r#"<p class="tkey"><i class="d g">●</i> ok <i class="d y">◐</i> partial <i class="d r">●</i> broken <i class="d u">·</i> not read &middot; <small>A line names only what is not ok of its hooks, rules, skills, MCPs, memory carry, project, face, name, sign-in, waiter and program version. Press it to open it, or a yellow or red word for its reason and what to do.</small></p>"#); }
    if setup && (!unread_by_dot.is_empty() || helpers_unread > 0) {
        let mut bits: Vec<String> = unread_by_dot
            .iter()
            .map(|(lab, (n, why))| format!("{n} {lab} ({})", clip(why, 48)))
            .collect();
        if helpers_unread > 0 {
            bits.push(format!("{helpers_unread} helpers (no bound child census)"));
        }
        let _ = write!(out, r#"<p class="sub ag-nr">Not read: {}.</p>"#, esc(&bits.join(" · ")));
    }

    // One collapsed fold for Gone, Archived, and Retired agents (unless already shown via ?all=1 / ?state=).
    if !show_all && state_filter.is_empty() && !left_out.is_empty() {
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

    out.push_str(&same_cli(&["fleet seat list --json", "fleet capacity board", "fleet ready", "fleet dm SEAT"]));
}

type ColGetter = for<'r> fn(&'r AgentRow<'_>) -> &'r str;
type ColSpec = (&'static str, &'static str, ColGetter);

struct AgentDrawCtx<'a> {
    active_cols: &'a [ColSpec],
    hand: Hand<'a>,
    /// The Setup tab's rows carry the eleven dots and every sensor's reading; the full list carries the last words.
    setup: bool,
    compact_ok_dots: bool,
    zone: &'a fleetd_infra::time::Zone,
    /// (label, reading) pairs carried identically by two or more compact rows: stated once beside the list.
    grouped_dots: &'a BTreeSet<(String, String)>,
    /// Counts of each helpers `agents_why` reason across the rows, for the same once-only statement.
    grouped_whys: &'a BTreeMap<String, usize>,
    /// Setup rows' clipped `reason` texts that two or more rows share, stated once beside the list.
    grouped_reasons: &'a BTreeMap<String, usize>,
}

/// The repeated compact-row readings stated once for the whole list instead of on every row.
fn is_grouped_row_text(d: &DotReading) -> bool {
    (d.key == "hooks" && d.dot != "ok" && d.reading.contains("hook record past stale window"))
        || (d.key == "carry" && d.dot == "unknown" && d.reading.contains("has no memory carry mechanism"))
}
fn is_grouped_agents_why(w: &str) -> bool { w == "UNKNOWN: no unique live seat process was proved" }

/// A mood as every page draws it (from `roster::enrich_mood`): its face, and the reason the agent gave one press away. One
/// that is not now's is pale and says its age. In a row that is itself pressed open (`in_row`) the reason stands in what
/// opens, and the face is no press of its own. No reading: an empty cell.
fn mood_face_cell(r: &Value, in_row: bool, compact: bool) -> String {
    let m = &r["mood"];
    let face = m["face"].as_str().unwrap_or("");
    if m["level"].is_null() || face.is_empty() {
        // A long list says nothing about each empty cell.
        return if compact { r#"<span class="mf"></span>"#.to_owned() } else { r#"<span class="mf u" title="no reading: the seat has not checked in"></span>"#.to_owned() };
    }
    let (word, said) = (m["mood"].as_str().unwrap_or(""), m["said"].as_str().unwrap_or(""));
    let ago = m["age_s"].as_u64().map(ago_words).unwrap_or_default();
    let old = old_mood(m);
    let (class, age) = if old { ("mf old", format!("<small>{ago}</small>")) } else { ("mf", String::new()) };
    let when = if ago.is_empty() { word.to_owned() } else { format!("{word}, {ago} ago") };
    // The compact row says the word itself.
    if compact { return format!(r#"<span class="{class}">{}{age}</span>"#, esc(face)); }
    if in_row || said.is_empty() || said == word {
        let title = if said.is_empty() || said == word { when } else { format!("{when}: {said}") };
        return format!(r#"<span class="{class}" title="{}">{}{age}</span>"#, esc(&title), esc(face));
    }
    format!(r#"<details class="{class}"><summary title="{0}" aria-label="Mood: {0}">{1}{age}</summary><p>{2}{0}: {3}</p></details>"#,
        esc(&when), esc(face), if old { "Old mood. " } else { "" }, esc(said))
}

/// Whether a mood is not now's, by either bound.
fn old_mood(m: &Value) -> bool { m["old"] == true || m["stale"] == true }

/// Home's rows for `seats`, from the read the Agents page holds: each agent's mood, what it last said has changed
/// (`statuses` reads that), and why it cannot go on where that is so.
pub(crate) fn going_of(data: &PageData, seats: &[(String, bool)], places: &Map<String, Value>, statuses: impl FnOnce(&[(&str, &str, &str)]) -> Vec<Value>, zone: &fleetd_infra::time::Zone) -> Vec<look_home::Going> {
    let now_s = now_unix_s();
    let rows: Vec<Option<AgentRow<'_>>> = seats.iter().map(|(seat, _)| {
        rows_of(data, "records").iter().find(|r| pick(r, &["seat"]) == *seat).map(|r| parse_agent_row(data, r, now_s, zone))
    }).collect();
    let asked: Vec<(&str, &str, &str)> = seats.iter().zip(&rows).map(|((seat, _), r)| r.as_ref().map_or((seat.as_str(), "its program", ""), |r| (seat.as_str(), r.program.as_str(), r.face.as_str()))).collect();
    let said = statuses(&asked);
    seats.iter().zip(&rows).zip(said).map(|(((seat, lane), row), said)| {
        let at = said["at"].as_f64();
        let words = said["status"].as_str().map(str::to_owned).or_else(|| crate::chat::answer_line(&serde_json::json!({"said": said})).map(|(line, _)| line));
        look_home::Going {
            seat: seat.clone(),
            lane: *lane,
            mood: row.as_ref().map_or_else(|| mood_face_cell(&Value::Null, false, false), |r| mood_face_cell(r.raw, false, false)),
            age: at.filter(|_| words.is_some()).map(|at| ago_words((now_s - at).max(0.0) as u64)),
            words: words.unwrap_or_else(|| said["why"].as_str().unwrap_or("its words were not read").to_owned()),
            trouble: row.as_ref().and_then(|r| trouble_of(r, now_s, zone)),
            idle: row.as_ref().and_then(|r| look_seats::places(places.get(&r.seat)?, r.running, now_s, zone)).filter(|p| p.warn).map(|p| p.said),
        }
    }).collect()
}

/// Why an agent cannot go on, and since when: it is down or its sensor says so, else what it said itself, while that is
/// its mood of now.
fn trouble_of(r: &AgentRow<'_>, now_s: f64, zone: &fleetd_infra::time::Zone) -> Option<String> {
    let clock = |at: f64| zone.day_clock(at as i64, zone.date_at(now_s as i64));
    if let Some(why) = stuck_why(r, zone) {
        let since = r.raw["down_since"].as_f64().map_or_else(|| format!(", last turn {}", if r.last_str == "-" { "not read" } else { &r.last_str }), |at| format!(" since {}", clock(at)));
        let down = is_proven_down(&r.state);
        // The reason of one that is down stands without its state's word, which the line opens with.
        let why = if down && !r.reason.is_empty() { &r.reason } else { &why };
        return Some(format!("{}{}: {}", if down { "Down" } else { "Stuck" }, esc(&since), reason_html(why, 200)));
    }
    let m = &r.raw["mood"];
    let said = m["said"].as_str().filter(|s| !s.is_empty())?;
    let low = m["blocked"] == true || m["level"].as_u64().is_some_and(|l| l <= 2);
    (low && !old_mood(m)).then(|| format!("{} since {}: {}", if m["blocked"] == true { "Stuck" } else { "Unhappy" }, m["at"].as_f64().map_or_else(|| "a time not read".to_owned(), clock), esc(said)))
}

fn draw_agent_item(r: &AgentRow<'_>, ctx: &AgentDrawCtx<'_>, out: &mut String) {
    let AgentDrawCtx { active_cols, compact_ok_dots, setup, .. } = *ctx;
    let _ = write!(out, r#"<details data-seat="{}"><summary>"#, esc(&r.seat));

    // Col 0: Narrow Mood face column
    out.push_str(&mood_face_cell(r.raw, true, compact_ok_dots));

    // Col 1: Face + Name
    let face_pfx = if r.face.is_empty() {
        String::new()
    } else if compact_ok_dots {
        format!("{} ", esc(&r.face))
    } else {
        format!(r#"<span class="face">{}</span> "#, esc(&r.face))
    };
    let _ = write!(out, r#"<span class="n">{face_pfx}<b>{}</b></span>"#, esc(if r.seat.is_empty() { "?" } else { &r.seat }));

    // Said only on a row whose folder is behind, right after the state word so a narrow cell does not cut it off.
    let behind = match r.behind.flatten() {
        Some(n) if n > 0 && !setup => format!(r#" · <span class="warn">folder {n} behind main</span>"#),
        _ => String::new(),
    };

    // Col 2: State & what it does now (state word is ALWAYS neutral; colour ONLY on the trouble phrase!)
    let st_label = if r.answers { "Answers only" } else if r.state.is_empty() { "?" } else { &r.state };
    if let Some((tone, ref msg)) = r.problem {
        let _ = write!(out, r#"<span class="s">{}{behind} · <span class="{tone}">{}</span></span>"#, esc(st_label), esc(msg));
    } else {
        let mood_word = r.raw["mood"]["mood"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("no reading") && !old_mood(&r.raw["mood"]));
        let now_txt = mood_word.map(|w| format!(" · mood {w}")).unwrap_or_default();
        let _ = write!(out, r#"<span class="s">{}{behind}{}</span>"#, esc(st_label), esc(&now_txt));
    }

    // Col 3: 24h activity strip
    let _ = write!(out, r#"<span class="sp">{}</span>"#, esc(&r.spark));

    // Col 4: Helpers ("1 of 4" or count or faint dot)
    let helpers_txt = match (r.running, r.cap) {
        (Some(run), Some(cap)) => helpers_of(run, cap),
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
    let _ = write!(out, "<span{last_cls}>{}{stale_mark}</span>", esc(r.last_str.trim_end_matches(" ago")));

    // 11 aligned dots in fixed order (green is default color of .ag-dots i; only non-green carries a class)
    if !setup {
        let said = r.raw.get("said").and_then(|s| s.get("text").or_else(|| s.get("why"))).and_then(Value::as_str).unwrap_or(if ctx.hand.signed_in { "not read" } else { "" });
        let _ = write!(out, "<span>{}</span></summary><div>", esc(&clip(&crate::sensors::one_line(said, &r.face).split_whitespace().collect::<Vec<_>>().join(" "), 120)));
        draw_agent_body(r, ctx, out);
        out.push_str("</div></details>");
        return;
    }
    out.push_str(r#"<span class="ag-dots">"#);
    for d in &r.eleven {
        let glyph = dot_glyph(d.dot);
        let cls_attr = match d.dot { "ok" => "", "warn" => r#" class="y""#, "bad" => r#" class="r""#, _ => r#" class="u""# };
        if !compact_ok_dots || (d.key == "carry" && d.dot == "bad") {
            let trait_k = if d.key == "cred" { "cred_home" } else { d.key };
            let col_attr = match d.dot { "ok" => "green", "warn" => "yellow", "bad" => "red", _ => "unknown" };
            let _ = write!(out, r#"<i{cls_attr} data-trait="{trait_k}" data-color="{col_attr}">{glyph}</i>"#);
        } else {
            let _ = write!(out, "<i{cls_attr}>{glyph}</i>");
        }
    }
    out.push_str("</span></summary><div>");
    draw_agent_body(r, ctx, out);
    out.push_str("</div></details>");
}

/// An agent's reason cut to `cap`; a rest in plain words, its times drawn as every other time of the page is.
fn reason_html(reason: &str, cap: usize) -> String {
    match crate::seat_rest::plain(reason) {
        Some(rest) => esc(&rest).split_inclusive(' ').map(|word| {
            let at = word.trim_end().trim_end_matches([',', ':']);
            if at.len() == 20 && crate::decisions::stamp_epoch(at).is_some() { format!(r#"<time datetime="{at}">{at}</time>{}"#, &word[at.len()..]) } else { word.to_owned() }
        }).collect(),
        None => free_text(&clip(reason, cap)),
    }
}

/// What an opened row says of its agent: who it is, its sensors on the Setup tab, its helpers and processes, and his acts.
fn draw_agent_body(r: &AgentRow<'_>, ctx: &AgentDrawCtx<'_>, out: &mut String) {
    let AgentDrawCtx { hand, compact_ok_dots, zone, setup, grouped_dots, grouped_whys, grouped_reasons, .. } = *ctx;
    out.push_str("<p>");

    // 1. Identity + role, provider, project link, baseload, cred_home, folder, reason, status, mood
    if compact_ok_dots {
        let mut parts: Vec<String> = Vec::new();
        if !r.model.is_empty() { parts.push(esc(&r.model)); }
        if !r.role.is_empty() { parts.push(esc(&r.role)); }
        if r.baseload { parts.push("baseload".into()); }
        if !r.folder.is_empty() { parts.push(esc(short_path(&r.folder))); }
        if !r.reason.is_empty() && !grouped_reasons.contains_key(&clip(&r.reason, 48)) { parts.push(reason_html(&r.reason, 48)); }
        if r.held && !r.answers { parts.push("held".into()); }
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
        if !r.reason.is_empty() { let _ = write!(out, " · {}", reason_html(&r.reason, 120)); }
        if r.held && !r.answers { out.push_str(" · held"); }
    }
    // The seat's land share over the window (crate::land_share::card_field), on the rows of seats the door decided for.
    if let Some(lands) = r.raw.get("lands").and_then(|l| l.get("text")).and_then(Value::as_str) {
        let _ = write!(out, " · {}", esc(lands));
    }
    if r.code_word != "on" && r.code_word != "n/a" && (!compact_ok_dots || r.code_cls == "bad") {
        let _ = write!(out, " · code {}", esc(&r.code_word));
        if !r.code_why.is_empty() { let _ = write!(out, " ({})", esc(&clip(&r.code_why, 70))); }
    }
    if r.can != "ok" && r.can != "unknown" && !r.answers {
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
        let old = old_mood(&r.raw["mood"]);
        let skip_empty_mood = compact_ok_dots && word.eq_ignore_ascii_case("no reading") && lvl.is_none();
        if !skip_empty_mood && (!word.is_empty() || lvl.is_some()) {
            out.push_str(" · ");
            // The row's first column draws the same face.
            if !face.is_empty() && !old && !compact_ok_dots { let _ = write!(out, "{} ", esc(face)); }
            let _ = write!(out, "{}", esc(word));
            if let Some(l) = lvl { let _ = write!(out, " {l}/5"); }
            if let Some(a) = age { let _ = write!(out, " {} ago", ago_words(a)); }
            if old { out.push_str(", not its mood of now"); }
            // The compact rows of the Setup tab give the reason of a low or an old one; every other list gives each one's.
            if !said.is_empty() && said != word && (!compact_ok_dots || old || lvl.is_some_and(|l| l <= 2) || m.get("blocked") == Some(&Value::Bool(true))) { let _ = write!(out, ": {}", esc(&clip(said, 90))); }
        }
    }
    out.push_str("</p>");
    if setup { draw_sensors(r, compact_ok_dots, grouped_dots, out); }
    draw_helpers(r, compact_ok_dots, Some(grouped_whys), out);
    draw_processes(r, compact_ok_dots, out);
    draw_row_acts(r, hand, compact_ok_dots, setup, out);
}

/// What to do about a yellow or red dot. Each names a press on the agent's page or the one command that writes the thing.
fn remedy(key: &str) -> &'static str {
    match key {
        "hooks" => "Relaunch it: a start writes its hooks again.",
        "rules" => "Relaunch it: a start writes its guide again.",
        "mcps" => "Relaunch it: a start carries the standard MCP servers.",
        "skills" => "Run fleet skills sync --apply: it links the skills into every home.",
        "carry" => "It turns green once this session has written its memory file.",
        "project" => "Its record names no project, or a folder that is gone: ask its project's lead to correct it.",
        "face" => "The agent invents and claims its own: fleet seat face <glyph>.",
        "name" => "Run fleet seat rename: a name begins with its project's.",
        "cred" | "cred_home" => "Look at its account under Capacity, Accounts.",
        "waiter" => "Wake it: an agent waits for messages again once it runs.",
        _ => "Relaunch it: a start runs the installed version.",
    }
}

/// Each yellow or red dot of one agent with its whole reason and what to do. A press on a dot in the list asks for this
/// page and shows the line of that dot (assets/console_seats.js), so a list of forty agents need not carry them all.
fn draw_not_right(r: &AgentRow<'_>, out: &mut String) {
    for (i, d) in r.eleven.iter().enumerate().filter(|(_, d)| matches!(d.dot, "bad" | "warn")) {
        let _ = write!(
            out,
            r#"<p data-dot="{i}"><b class="{}">{}: {}</b> {}</p>"#,
            if d.dot == "bad" { "bad" } else { "warn" }, esc(ELEVEN_DOTS.get(i).map_or(d.label, |(_, full)| full)), esc(&d.reading), esc(remedy(d.key)),
        );
    }
}

fn draw_sensors(r: &AgentRow<'_>, compact_ok_dots: bool, grouped_dots: &BTreeSet<(String, String)>, out: &mut String) {
    out.push_str("<p>");
    // All 9 capabilities + Memory carry + any non-green extra traits.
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
        write_dot(carry, if carry.dot == "ok" { 56 } else if compact_ok_dots { 64 } else { 80 });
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
    out.push_str("</p>");
}

/// Helpers, swarms, or why they did not read (never drawn as none).
fn draw_helpers(r: &AgentRow<'_>, compact_ok_dots: bool, grouped_whys: Option<&BTreeMap<String, usize>>, out: &mut String) {
    let fmt_agent = |a: &TeamAgent| format!("<b>{}</b> <small>{}, {} ago</small>", esc(&a.label), esc(&a.kind), ago_words(a.age_s));
    if let Some(w) = &r.agents_why {
        let grouped_why = compact_ok_dots && (is_grouped_agents_why(w) || grouped_whys.and_then(|g| g.get(w)).copied().unwrap_or(0) >= 2);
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
}

fn draw_processes(r: &AgentRow<'_>, compact_ok_dots: bool, out: &mut String) {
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
}

/// The agent's own page, and the owner's acts on it, only for a reader who may act (never widen console.write_routes for
/// it). A long Setup list carries the link alone: the acts stand on that page.
fn draw_row_acts(r: &AgentRow<'_>, hand: Hand<'_>, compact_ok_dots: bool, setup: bool, out: &mut String) {
    if r.seat.is_empty() { return; }
    let _ = write!(out, r#"<p class="ag-act"><a href="?seat={}">card</a>"#, qenc(&r.seat));
    if !(compact_ok_dots && setup) {
        out.push_str(&look_seats::acts(&r.seat, &r.state, r.held || r.can == "resting", hand));
    }
    if hand.door.is_some() && !(compact_ok_dots && setup) {
        let _ = write!(out, r#"<a href="/seats?seat={}&amp;action=rename#rename">Rename</a>"#, qenc(&r.seat));
    }
    if hand.door.is_some() && !compact_ok_dots {
        let _ = write!(out, r#"<a href="/seats?seat={}&amp;action=more#act">More</a>"#, qenc(&r.seat));
    }
    out.push_str("</p>");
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


// -- /trace ---------------------------------------------------------------------------------
//
// The raw timeline, as `fleet q trace --json` draws it (a Chrome Trace Event document: `ph` X/i/b/e/s/f/C/M,
// `ts` and `dur` in microseconds). Every traceEvents row is listed whole, oldest first, in pages; the page
// only shapes the document for reading (names from its metadata events, durations, epochs as ISO), it never
// drops or summarises a row.

/// One traceEvents row, kept whole: its raw fields, the name its thread metadata declares, and its time.
pub(crate) struct TraceRow { ts_us: Option<i64>, dur_us: Option<i64>, ph: String, name: String, seat: String, track: String, args: Option<Value> }

/// Microseconds per second: the trace document's `ts`/`dur` unit (Chrome Trace Event format).
const US_PER_S: i64 = 1_000_000;

/// A `ts` as microseconds: the trace document's own integer, else an epoch (seconds or milliseconds) or an
/// ISO stamp through the same normalization the rest of the console reads times with.
fn parse_ts_us(v: &Value) -> Option<i64> {
    if let Some(us) = v.as_i64() { return Some(us); }
    epoch_secs(v).map(|secs| (secs * US_PER_S as f64).round() as i64)
}

/// A page address with the window, seat, kind and tab it names (`tab` only when it is not the first, so the bare
/// address stays the default view) plus one extra pair.
fn trace_href(since: &str, until: &str, seat: &str, cat: &str, tab: &str, extra: Option<(&str, &str)>) -> String {
    let mut pairs: Vec<(&str, &str)> = [("since", since), ("until", until), ("seat", seat), ("cat", cat)]
        .into_iter().filter(|&(_, v)| !v.is_empty()).collect();
    if !tab.is_empty() && tab != TRACE_TABS[0].0 { pairs.push(("tab", tab)); }
    if let Some((k, v)) = extra { if !v.is_empty() { pairs.push((k, v)); } }
    if pairs.is_empty() { "/trace".into() }
    else { format!("/trace?{}", pairs.into_iter().map(|(k, v)| format!("{}={}", qenc(k), qenc(v))).collect::<Vec<_>>().join("&")) }
}

fn trace_head(query: &Map<String, Value>) -> (String, &'static str) {
    let on = look::tab_on(&TRACE_TABS, query);
    let keep = kept_query(query, &["page"]);
    (navplan::experimental_strip("trace", "/trace", navplan::Here { route: "/trace", on: Some(on), keep: &keep }), on)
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
pub(crate) fn draw_trace_row_html(r: &TraceRow, zone: &fleetd_infra::time::Zone) -> String {
    // The console's short form of an instant; the element keeps the full one.
    let time = r.ts_us.map_or_else(String::new, |us| look_feed::stamp(us as f64 / 1e6, fleetd_infra::time::now_epoch(), zone));
    let dur = match (r.ph.as_str(), r.dur_us) {
        ("X", Some(us)) => dur_words(us),
        (_, Some(us)) if us > 0 => dur_words(us),
        _ => "-".into(),
    };
    let args = r.args.as_ref().map(val_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into());
    format!(
        r#"<tr><td class="id" data-l="Time">{}</td><td class="seat" data-l="Seat" title="{}">{}</td><td data-l="Track">{}</td><td data-l="Kind"><span class="pill">{}</span></td><td data-l="Event">{}</td><td data-l="Duration">{}</td><td class="sub" data-l="Arguments"><code>{}</code></td></tr>"#,
        time, esc(&r.seat), esc(&r.seat), esc(&r.track),
        esc(format!("{} {}", r.ph, phase_word(&r.ph)).trim()), esc(&r.name), esc(&dur), esc(&args),
    )
}

/// What the page orders, filters and counts a row by, read in place: a window is tens of thousands of rows and the page
/// draws [`TRACE_PAGE_SIZE`] of them, so only those are copied out ([`trace_row`]).
struct TraceKey<'a> { ts_us: Option<i64>, seat: &'a str, cat: &'a str, raw: &'a Value }

/// Every row of the document, oldest first (the document lists metadata first and slices in build order).
fn trace_keys(data: &PageData) -> Vec<TraceKey<'_>> {
    fn word<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(Value::as_str).unwrap_or_default() }
    let mut rows: Vec<TraceKey<'_>> = rows_of(data, "rows").iter()
        .map(|v| TraceKey { ts_us: v.get("ts").and_then(parse_ts_us), seat: word(v, "seat"), cat: word(v, "cat"), raw: v })
        .collect();
    rows.sort_by_key(|r| r.ts_us);
    rows
}

/// One row to draw, with its thread's declared name on it.
fn trace_row(r: &TraceKey<'_>) -> TraceRow {
    TraceRow {
        ts_us: r.ts_us,
        dur_us: r.raw.get("dur").and_then(parse_ts_us),
        ph: pick(r.raw, &["ph"]),
        name: pick(r.raw, &["name"]),
        seat: r.seat.to_owned(),
        track: pick(r.raw, &["track"]),
        args: r.raw.get("args").filter(|a| !a.is_null()).cloned(),
    }
}

/// /trace: the tab strip, the window chips and filter form, the document's counts, the seat strip and the kind strip
/// (all above the sheet, so every tab keeps them), then one sheet: Now previews the window's newest rows, Rows pages
/// through every raw row in pages of [`TRACE_PAGE_SIZE`]. The notes and the CLI line that prints the same document
/// close the page.
pub(crate) fn draw_trace(data: &PageData, query: &Map<String, Value>, age_s: u64, out: &mut String) {
    let since_param = qopt(query, "since");
    let since = since_param.clone().unwrap_or_else(|| DEFAULT_SINCE.into());
    let (until, seat) = (qstr(query, "until"), qstr(query, "seat"));
    let cat = qopt(query, "cat").or_else(|| qopt(query, "kind")).unwrap_or_default();
    let all_rows = trace_keys(data);
    let (strip, on) = trace_head(query);

    let all_seats: Vec<String> = all_rows.iter().filter(|r| !r.seat.is_empty() && r.seat != "bones")
        .map(|r| r.seat).collect::<BTreeSet<_>>().into_iter().take(24).map(str::to_owned).collect();
    let filtered: Vec<&TraceKey<'_>> = all_rows.iter()
        .filter(|r| seat.is_empty() || r.seat == seat)
        .filter(|r| cat.is_empty() || r.cat == cat)
        .collect();
    let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &filtered { if !r.cat.is_empty() { *by_kind.entry(r.cat).or_insert(0) += 1; } }

    let span = format!(
        "{} .. {}",
        opt_str(&data.facts, "from").unwrap_or(&since),
        opt_str(&data.facts, "until_ts").unwrap_or(if until.is_empty() { "now" } else { &until }),
    );
    out.push_str(&strip);
    let _ = write!(out, r#"<p class="meta">{}; read {} ago</p>"#, esc(&span), ago_words(age_s));

    out.push_str(r#"<div class="chips">"#);
    for &w in TRACE_WINDOWS {
        out.push_str(&chip(since == w && until.is_empty(), &trace_href(w, "", &seat, &cat, on, None), w));
    }
    let cat_in = if cat.is_empty() { String::new() } else { format!(r#"<input type="hidden" name="cat" value="{}">"#, esc(&cat)) };
    let tab_in = if on == TRACE_TABS[0].0 { String::new() } else { format!(r#"<input type="hidden" name="tab" value="{}">"#, esc(on)) };
    let _ = write!(
        out,
        r#" {}</div><form class="find" method="get" action="/trace"><input name="since" value="{}" placeholder="since (e.g. 1h)" aria-label="Since"><input name="until" value="{}" placeholder="until (optional)" aria-label="Until"><input name="seat" value="{}" placeholder="seat (optional)" aria-label="Seat">{cat_in}{tab_in}<button type="submit">Apply</button></form>"#,
        chip(false, &trace_href(&since, &until, &seat, &cat, "", Some(("format", "json"))), "JSON"),
        esc(&since), esc(&until), esc(&seat),
    );

    let _ = write!(out, r#"<div class="stats"><b>{}</b> rows"#, filtered.len());
    for (k, n) in &by_kind { let _ = write!(out, " <b>{n}</b> {}", esc(k)); }
    if let Some(edges) = data.facts.get("edges").and_then(Value::as_object) {
        for (k, v) in edges { if let Some(n) = as_u64(v) { let _ = write!(out, " <b>{n}</b> {} edge", esc(k)); } }
    }
    out.push_str("</div>");

    if !all_seats.is_empty() {
        let mut seats = chip(seat.is_empty(), &trace_href(&since, &until, "", &cat, on, None), "All seats");
        for name in &all_seats { seats.push_str(&chip(seat == *name, &trace_href(&since, &until, name, &cat, on, None), name)); }
        out.push_str(&crate::look::pick("Agent", if seat.is_empty() { "all" } else { &seat }, &seats, false));
    }

    let _ = write!(out, r#"<div class="chips">{}"#, chip(cat.is_empty(), &trace_href(&since, &until, &seat, "", on, None), "All kinds"));
    let extra: BTreeSet<&str> = all_rows.iter().filter(|r| !r.cat.is_empty() && !TRACE_CATEGORIES.contains(&r.cat)).map(|r| r.cat).collect();
    for c in TRACE_CATEGORIES.iter().copied().chain(extra) {
        out.push_str(&chip(cat == c, &trace_href(&since, &until, &seat, c, on, None), c));
    }
    out.push_str("</div>");

    let suf = if cat.is_empty() { String::new() } else { format!(" for category {}", esc(&cat)) };
    // One reading of the system's zone for the page: each is a file read.
    let zone = fleetd_infra::time::Zone::local();
    let table = |shown: &[&TraceKey<'_>], head: &str| -> String {
        let mut t = format!(r#"{head}<div class="scroll"><table class="cols"><tr><th>Time</th><th>Seat</th><th>Track</th><th>Kind</th><th>Event</th><th>Duration</th><th>Arguments</th></tr>"#);
        for r in shown {
            t.push_str(&draw_trace_row_html(&trace_row(r), &zone));
        }
        t.push_str("</table></div>");
        t
    };
    let body = match on {
        "rows" => {
            let max_page = filtered.len().saturating_sub(1) / TRACE_PAGE_SIZE;
            let page = qstr(query, "page").parse::<usize>().unwrap_or(0).min(max_page);
            let (start, end) = (page * TRACE_PAGE_SIZE, ((page + 1) * TRACE_PAGE_SIZE).min(filtered.len()));
            let shown = if start < filtered.len() { &filtered[start..end] } else { &[] };
            let mut b = format!(r#"<h2>Every row <small>{} in the window, oldest first</small></h2>"#, filtered.len());
            if filtered.len() > TRACE_PAGE_SIZE {
                let s_arg = since_param.as_deref().unwrap_or("");
                let mut links = Vec::new();
                if page > 0 { links.push(format!(r#"<a href="{}">Previous</a>"#, esc(&trace_href(s_arg, &until, &seat, &cat, on, Some(("page", &(page - 1).to_string())))))); }
                if page < max_page { links.push(format!(r#"<a href="{}">Next</a>"#, esc(&trace_href(s_arg, &until, &seat, &cat, on, Some(("page", &(page + 1).to_string())))))); }
                let _ = write!(b, r#"<p class="notice">Rows {}-{end} of {}. {}</p>"#, start + 1, filtered.len(), links.join(" | "));
            }
            if shown.is_empty() {
                let _ = write!(b, r#"<p class="notice">No trace events in this window{suf}.</p>"#);
            } else {
                b.push_str(&table(shown, ""));
            }
            b
        }
        _ => {
            // Now: the newest rows of the window, most recent first — the answer to "what just happened".
            let take = filtered.len().min(TRACE_NOW_ROWS);
            let shown: Vec<&TraceKey<'_>> = filtered.iter().rev().take(take).copied().collect();
            if shown.is_empty() {
                format!(r#"<p class="notice">No trace events in this window{suf}.</p>"#)
            } else {
                table(&shown, &format!(r#"<h2>Newest <small>the {take} latest of {} rows, most recent first; <a href="{}">every row</a></small></h2>"#, filtered.len(), esc(&trace_href(&since, &until, &seat, &cat, "rows", None))))
            }
        }
    };
    out.push_str(&look::sheet(on, &body));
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

use fleetd_infra::time::now_epoch as now_unix_s;
fn age_since(now_s: f64, at_s: f64) -> u64 { if now_s.is_finite() && at_s.is_finite() { (now_s - at_s).max(0.0) as u64 } else { 0 } }
fn opt_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) }
pub(crate) fn state_of(r: &Value) -> String { pick(r, &["state", "status"]) }
/// Working, not merely listening: the Agents page's lead and Home's tile ask this one.
pub(crate) fn says_working(state: &str) -> bool { st_in(state, &["working"]) }
fn st_in(st: &str, list: &[&str]) -> bool { let t = st.trim(); list.iter().any(|k| t.eq_ignore_ascii_case(k)) }
fn pill(cls: &str, text: &str) -> String { format!(r#"<span class="pill {cls}">{}</span>"#, esc(text)) }
fn chip(on: bool, href: &str, label: &str) -> String { format!(r#"<a class="pill{}" href="{}">{}</a>"#, if on { " ok" } else { "" }, esc(href), esc(label)) }

fn seat_face(data: &PageData, r: &Value, seat: &str) -> String {
    data.facts.get("faces").and_then(|f| f.get(seat)).and_then(Value::as_str)
        .filter(|face| !face.trim().is_empty()).map_or_else(|| pick(r, &["face"]), str::to_owned)
}

pub(crate) fn clip(s: &str, cap: usize) -> String {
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
    use super::{ago_words, draw_trace_row_html, page_age_s};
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

    /// The /trace Time column is ISO from the document's microsecond `ts`, never a raw epoch: the trace document's own
    /// integer is microseconds, and a complete slice's `dur` is drawn as a duration while an instant's is "-".
    #[test]
    fn trace_row_renders_iso_time_and_a_duration_only_when_it_has_one() {
        let mk = |ph: &str, ts_us: Option<i64>, dur_us: Option<i64>| super::TraceRow {
            ts_us, dur_us, ph: ph.into(), name: "REPL".into(),
            seat: "s1".into(), track: "lead".into(), args: Some(json!({"tool_use_id": "toolu_1"})),
        };
        let html = draw_trace_row_html(&mk("X", Some(1_797_296_719_001_000), Some(221_000)), &fleetd_infra::time::Zone::utc());
        assert!(html.contains("<time datetime=\"2026-12-15T01:05:19Z\">"), "microsecond ts not read as an instant: {html}");
        assert!(!html.contains(">1797296719001000"), "raw epoch leaked into the cell text: {html}");
        assert!(html.contains("221.0ms"), "a complete slice draws its duration: {html}");
        assert!(html.contains("toolu_1"), "the row's arguments are drawn: {html}");
        let instant = draw_trace_row_html(&mk("i", Some(1_797_296_719_000_000), None), &fleetd_infra::time::Zone::utc());
        assert!(instant.contains("<td data-l=\"Duration\">-</td>"), "an instant has no duration: {instant}");
        let none = draw_trace_row_html(&mk("i", None, None), &fleetd_infra::time::Zone::utc());
        assert!(none.contains("<td class=\"id\" data-l=\"Time\"></td>"), "an unparseable time renders empty, not raw: {none}");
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
        let seats = |row: serde_json::Value| { let mut d = ok(); d.facts.insert("records".into(), json!([row])); super::draw("seats", &d, None, json!({"tab": "setup"}).as_object().unwrap()) };
        let html = seats(json!({"seat": "seat-x", "state": "Working", "worktree": long, "reason": format!("held {long}")}));
        assert_eq!(html.matches("srv/<wbr>node-a").count(), 2, "a break in the Where cell and in Why: {html}");
        assert!(html.contains("<wbr>."), "{html}");
        assert!(!html.contains("se<wbr>"), "a plain word is not split: {html}");
        let plain = seats(json!({"seat": "seat-x", "state": "Working", "worktree": "/srv/p", "reason": "resting"}));
        assert!(plain.contains("resting") && plain.contains("/srv/p"), "{plain}");
    }

    /// An agent he just started reads Starting with no press; a sign or a crash is shown.
    #[test]
    fn an_agent_he_just_started_reads_starting_and_a_rest_reads_in_plain_words() {
        let page = |state: &str, reason: &str, started: bool| {
            let mut d = PageData::ready(vec![crate::backing::SourceReport::ready("seat records", std::path::Path::new("/state/seats"), true, 0)], Map::new());
            d.facts.insert("records".into(), json!([{"seat": "seat-a", "state": state, "reason": reason}]));
            let hand = super::Hand { door: Some("/owner/"), can_dm: true, can_picture: false, signed_in: true, missing: None };
            let reads = super::SeatsReads { tasks: &|| Ok(Vec::new()), lane: &|_| json!({"lines": []}), places: &Ok(Map::new()), starting: &|_| started };
            super::draw_seats_page(&d, hand, json!({"seat": "seat-a"}).as_object().unwrap(), &fleetd_infra::time::Zone::utc(), &reads)
        };
        for state in ["Asleep", "Unknown"] {
            let html = page(state, "no live process", true);
            assert!(html.contains("<small>Starting ") && html.contains(r#"data-starting="seat-a""#), "{state}: {html}");
            assert!(!html.contains(r#"data-act="resume""#) && !html.contains(r#"data-act="relaunch""#), "{state}: {html}");
        }
        for (state, started) in [("Working", true), ("Crashed", true), ("Asleep", false)] {
            assert!(!page(state, "", started).contains("Starting"), "{state}: what was read is shown");
        }
        let rest = page("Paused", r#"RESTING (owner pause since 2026-12-23T13:56:00Z: "Rested from the console"; recorded by sam; until 2026-12-23T15:00:00Z)"#, false);
        let time = |t: &str| format!(r#"<time datetime="{t}">{t}</time>"#);
        assert!(rest.contains(&format!("resting since {}, by you, until {}", time("2026-12-23T13:56:00Z"), time("2026-12-23T15:00:00Z"))), "{rest}");
        assert!(!rest.contains("RESTING") && !rest.contains("recorded by"), "{rest}");
    }

    /// The seat card carries the seat's land share: the row's `lands` text is drawn on its line, and a row with no
    /// `lands` field (no ticket decided in the window) draws none.
    #[test]
    fn a_seat_card_shows_its_land_share() {
        let ok = || PageData::ready(vec![crate::backing::SourceReport::ready("seat records", std::path::Path::new("/state/seats"), true, 0)], Map::new());
        let seats = |row: serde_json::Value| { let mut d = ok(); d.facts.insert("records".into(), json!([row])); super::draw("seats", &d, None, json!({"tab": "setup"}).as_object().unwrap()) };
        let policy = crate::land_share::Policy::SHIPPED;
        let share = crate::land_share::LandShare { landed: 3, not_landed: 5, resubmitted: 1 };
        let field = crate::land_share::card_field(Some(&share), &policy);
        let html = seats(json!({"seat": "seat-a", "state": "Working", "lands": field}));
        assert!(html.contains("lands 12h: 3 of 8 (38%)"), "{html}");
        let none = seats(json!({"seat": "seat-a", "state": "Working"}));
        assert!(!none.contains("lands 12h"), "{none}");
    }
}
