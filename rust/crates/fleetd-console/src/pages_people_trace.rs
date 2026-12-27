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
use std::path::Path;

const STALE_TURN_S: u64 = 3600;
const NO_PROJECT: &str = "no project";
const DEFAULT_SINCE: &str = "1h";
const TRACE_WINDOWS: &[&str] = &["15m", "1h", "6h", "24h"];
const TRACE_PAGE_SIZE: usize = 20;
const TRACE_NOW_ROWS: usize = 10;

pub(crate) const TRACE_TABS: [(&str, &str); 2] = [("now", "Now"), ("rows", "Rows")];

const CAPABILITIES: &[(&str, &str)] = &[
    ("beacon", "hears messages"), ("health", "seat health"), ("hooks", "hooks answering"),
    ("hookpaths", "hook programs"), ("rules", "rules injected"), ("skills", "skills"),
    ("mcps", "MCPs"), ("lanes", "lanes"), ("mood", "mood"), ("code_mode", "Code Mode"),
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
    ("Working", "ok"), ("Listening", "ok"), (look_seats::STARTING, ""), (fleetd_seats::state::RESTARTING, ""), ("Paused", ""), ("Unattended", "warn"), ("Asleep", ""),
    ("Unknown", "warn"), ("Gone", "warn"), ("Cut off", "bad"), ("Crashed", "bad"), ("Archived", ""), ("Retired", ""), ("Parked", ""),
];

/// The Agents page's one section, the table of agents. The menu's Agents row (crate::navplan::ROWS) draws it, followed by
/// the other pages it holds.
pub(crate) const TABS: [(&str, &str); 1] = [("agents", "Agents")];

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
        let reads = SeatsReads { tasks: &|| Err(crate::home_work::TASKS_NOT_BOUND.to_owned()), open_rows: &|| None, lane: &|_| Value::Null, places: &Ok(Map::new()), starting: &|_| false };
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
    pub open_rows: &'a dyn Fn() -> Option<Result<Vec<Value>, String>>,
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
    let on = TABS[0].0;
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
    // The watch over these signs stopped (crate::backing): what stands below is told to nobody.
    if let Some(at) = data.facts.get("not_watched_since").and_then(Value::as_f64) {
        let _ = write!(body, r#"<p class="notice warn">Not watched since {}.</p>"#, local_time_html(at as i64, zone));
    }
    if let Some(why) = hand.missing { let _ = write!(body, r#"<p class="notice warn">{}</p>"#, esc(why)); }
    if !one.is_empty() {
        match all_rows.iter().find(|r| r.seat == one) {
            Some(r) => {
                draw_one(r, hand, zone, reads, now_s, &mut body);
                body.push_str(&look_seats::more(&r.seat, &r.state, r.held || r.can == "resting", hand, query));
            }
            None => { let _ = write!(body, r#"<p>No agent named {}. <a href="/seats?show=all">All agents</a></p>"#, esc(&one)); }
        }
    } else {
        draw_agents(data, &all_rows, (hand, query), now_s, &mut body);
        draw_mood_day(data, reads, now_s, &mut body);
        draw_daily_check(data, zone, now_s, &mut body);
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

fn dot_order(d: &str) -> u8 {
    match d { "bad" => 0, "warn" => 1, "unknown" => 2, _ => 3 }
}
fn owes_no_reading(st: &str) -> bool {
    st_in(st, &["asleep", "saved only", "crashed", "gone", "retired", "archived", "parked", "paused", "unattended", "restarting"])
}
fn seat_order(st: &str) -> usize {
    SEAT_TONES.iter().position(|&(k, _)| k.eq_ignore_ascii_case(st)).unwrap_or(SEAT_TONES.len())
}
pub(crate) fn is_down_intent(st: &str) -> bool { st_in(st, &["paused", "unattended", "asleep", "retired", "parked", "archived"]) }
pub(crate) fn is_inactive(st: &str) -> bool { st_in(st, &["asleep", "paused", "parked", "unattended", "saved only", "retired", "archived", "gone"]) }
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

/// How many safety checks got no answer lately, where that is a sign (`roster.rs` check_hook_counters). Read from the
/// cell's verdict and count, never its words: a signed-out reader's are withheld.
fn unanswered_lately(r: &Value) -> Option<u64> {
    let o = raw_hooks_cap(r)?;
    let dot = o.get("dot").and_then(Value::as_str).map(norm_dot).unwrap_or_else(|| verdict_dot(o.get("verdict").and_then(Value::as_str).unwrap_or("")));
    o.get("unanswered_recent").and_then(as_u64).filter(|n| *n > 0 && dot == "bad")
}

/// An agent whose state did not read. It is neither living nor healthy nor in need: it is counted as not read.
fn is_unread(st: &str) -> bool { st.trim().is_empty() || st_in(st, &["unknown"]) }

/// One thing that is not all right with an agent, in words a stranger understands.
pub(crate) struct Fault {
    pub(crate) key: &'static str,
    /// "bad": it cannot do its work, or is not safe to leave. "warn": it works, with less.
    pub(crate) tone: &'static str,
    pub(crate) words: String,
    /// The reading it came from.
    pub(crate) why: String,
    /// What to do about it; empty when nothing is to be done by hand.
    pub(crate) advice: &'static str,
}

/// Every fault a sensor can report: its key, its words when red (empty: it is never more than amber), and when amber. The
/// order is the order of weight within one colour.
const FAULTS: &[(&str, &str, &str)] = &[
    ("health", "looks stuck", ""),
    ("beacon", "does not hear messages", ""),
    ("waiter", "does not hear messages", "may miss a message"),
    ("hooks", "safety checks do not run", "safety checks run only in part"),
    ("rules", "works without its rules", "some of its rules are missing"),
    ("carry", "may forget its work", "keeps its memory only in part"),
    ("code_mode", "", "works with slower tools"),
    ("skills", "", "some skills are missing"),
    ("mcps", "", "some tools are missing"),
    ("cred_home", "", "its account needs a look"),
    ("harness", "", "program is an older version"),
    ("project", "", "has no project on record"),
    ("name", "", "its name does not fit its project"),
    ("face", "", "has no picture of its own yet"),
];

const COMPLETE_SIGNS: &[&str] = &["face"];

/// The one list of an agent's faults, worst first: the count over the table, its last column, its opened part and its own
/// page all read this. One that does not run is only told down or out of allowance: its sensors say nothing of now. One on
/// another computer is judged by what it told of itself ([`fleetd_seats::told`]); nothing told, nothing judged.
fn faults_of(state: &str, reason: &str, (can, until): (&str, String), dots: (&[DotReading], &[DotReading]), unanswered: Option<u64>, silent: Option<&str>, test: bool) -> Vec<Fault> {
    let mut out: Vec<Fault> = Vec::new();
    if is_unread(state) { return out; }
    let (eleven, caps) = dots;
    if state == fleetd_seats::state::ELSEWHERE {
        // A sign it told too long ago reads unknown, so it is no fault.
        if let Some(d) = caps.iter().find(|d| d.key == "hooks" && matches!(d.dot, "bad" | "warn")) {
            let (tone, words) = if d.dot == "bad" { ("bad", "its hooks are off") } else { ("warn", "its hooks are silent") };
            out.push(Fault { key: "hooks", tone, words: words.into(), why: d.reading.clone(), advice: "" });
        }
        // Told too long ago it reads unknown, so it is no fault (fleetd_seats::told).
        if let Some(d) = dots.1.iter().find(|d| d.key == "skills" && d.dot == "warn") {
            out.push(Fault { key: fleetd_seats::told::CULTURE_SIGN, tone: "warn", words: "its skills are out of step".into(), why: d.reading.clone(), advice: "" });
        }
        if let Some(words) = silent {
            out.push(Fault { key: fleetd_seats::told::SILENT_SIGN, tone: "warn", words: words.into(), why: "it told and asked nothing since".into(), advice: "" });
        }
        return out;
    }
    // [`fleetd_seats::state`] says Restarting only inside the restart's time, and it comes before every sensor of the old process.
    let calm = is_inactive(state) || state == fleetd_seats::state::RESTARTING;
    if is_proven_down(state) { out.push(Fault { key: "down", tone: "bad", words: if st_in(state, &["crashed"]) { "its program crashed" } else { "was cut off" }.into(), why: reason.to_owned(), advice: remedy("down") }); }
    if matches!(can, "walled" | "refused") {
        out.push(Fault { key: "wall", tone: if calm { "warn" } else { "bad" }, words: format!("{}{until}", if can == "walled" { "out of allowance" } else { "its account is refused" }), why: String::new(), advice: remedy("wall") });
    }
    if calm || is_proven_down(state) { return out; }
    let bad = |d: &&DotReading| d.dot == "bad" && d.reading.contains(fleetd_seats::health::NEEDS_SIGNIN);
    let signin = eleven.iter().filter(|d| d.key == "cred_home").chain(caps.iter().filter(|d| d.key == "health")).find(bad);
    if let Some(d) = signin { out.insert(0, Fault { key: "signin", tone: "bad", words: "needs to sign in".into(), why: d.reading.clone(), advice: remedy("signin") }); }
    for &(key, red, amber) in FAULTS {
        if signin.is_some() && matches!(key, "health" | "cred_home") { continue; }
        // A test seat owes no face, no standing room, no mood: the signs that ask it to complete itself are skipped (item 66).
        // A real fault — stuck, down, no waiter, a lost hook — is not in this list, so it stays whatever the mark says.
        if test && COMPLETE_SIGNS.contains(&key) { continue; }
        let Some(d) = eleven.iter().chain(caps.iter().filter(|d| d.key != "hooks")).filter(|d| d.key == key && matches!(d.dot, "bad" | "warn") && (key != "harness" || d.dot == "bad")).min_by_key(|d| dot_order(d.dot)) else { continue };
        let (tone, words) = if d.dot == "bad" && !red.is_empty() { ("bad", red) } else { ("warn", amber) };
        let key = if key == "health" { "stuck" } else { key };
        if !words.is_empty() && !out.iter().any(|f| f.words == words) { out.push(Fault { key, tone, words: words.into(), why: format!("{}: {}", d.label, d.reading), advice: remedy(key) }); }
    }
    if let (Some(n), false) = (unanswered, out.iter().any(|f| f.key == "hooks" && f.tone == "bad")) {
        out.retain(|f| f.key != "hooks");
        out.push(Fault { key: "hooks", tone: "bad", words: format!("{n} of its safety checks got no answer in the last hour"), why: String::new(), advice: "" });
    }
    out.sort_by_key(|f| dot_order(f.tone));
    out
}

/// Signs of one agent that did not read, each with why.
type Unread = Vec<(&'static str, String)>;

pub(crate) fn signs(data: &PageData) -> Vec<(String, String, Vec<Fault>, Unread)> {
    let (now_s, zone) = (now_unix_s(), fleetd_infra::time::Zone::local());
    rows_of(data, "records").iter().map(|r| parse_agent_row(data, r, now_s, &zone)).map(|r| { let unread = r.unread(); (r.seat, r.state, r.faults, unread) }).collect()
}

impl AgentRow<'_> {
    /// Its state in one word (three for one on another computer). What is wrong with it stands in `faults`.
    fn word(&self) -> &str {
        if is_unread(&self.state) { return "Not read"; }
        let stuck = self.faults.iter().any(|f| matches!(f.key, "stuck" | "signin" | "wall") && f.tone == "bad");
        if let Some(asleep) = self.raw["asleep"].as_str() { return asleep; }
        let walled = matches!(self.can.as_str(), "walled" | "refused") && !self.faults.iter().any(|f| f.key == "signin");
        if stuck && !is_proven_down(&self.state) { if walled { "Walled" } else { "Stuck" } } else if self.held || self.answers || self.can == "resting" { "At rest" } else { fleetd_seats::state::shown(&self.state) }
    }
    /// Active: a turn under way, or one that listens, here or on another computer (and not asleep there), heard from within the hour.
    fn active_now(&self) -> bool {
        let up = st_in(&self.state, &["listening"]) || (self.state == fleetd_seats::state::ELSEWHERE && !self.raw["asleep"].is_string());
        says_working(&self.state) || (up && !self.held && self.raw.get("last_turn_age").or_else(|| self.raw.get("age_s")).and_then(as_u64).is_some_and(|a| a <= STALE_TURN_S))
    }
    /// A restart under way, or one that did not come back: its agent is not to drop out of the list the page opens with.
    fn restarts(&self) -> bool {
        st_in(&self.state, &[fleetd_seats::state::RESTARTING]) || (st_in(&self.state, &["crashed"]) && self.reason.contains(fleetd_seats::state::NOT_BACK))
    }
    /// A red fault, or a guest gone silent: its sign is amber, yet only a person or its keeper finds out why.
    fn needs_help(&self) -> bool { self.faults.iter().any(|f| f.tone == "bad" || f.key == fleetd_seats::told::SILENT_SIGN) }
    fn helpers(&self) -> String {
        match (self.running.or(self.kids), self.cap) {
            (Some(run), Some(cap)) => helpers_of(run, cap),
            (Some(run), None) => run.to_string(),
            _ if self.agents_why.is_some() => "not read".into(),
            _ => (self.ordinary.len() + self.swarms.values().map(Vec::len).sum::<usize>()).to_string(),
        }
    }
    /// Its signs that did not read, each with the reader's words, for one that runs here.
    fn unread(&self) -> Vec<(&'static str, String)> {
        if is_inactive(&self.state) || is_unread(&self.state) || self.state == fleetd_seats::state::ELSEWHERE { return Vec::new(); }
        FAULTS.iter().filter_map(|(key, ..)| {
            let dots: Vec<&DotReading> = self.eleven.iter().chain(&self.caps).filter(|d| d.key == *key).collect();
            let why = dots.iter().map(|d| d.reading.as_str()).find(|r| *r != "not read").unwrap_or("not read");
            (!dots.is_empty() && dots.iter().all(|d| d.dot == "unknown")).then(|| (*key, why.to_owned()))
        }).collect()
    }
    /// "Not all right": its worst faults, two where they fit, and how many more, or that there is none.
    fn wrong_cell(&self) -> String {
        let faults: Vec<&Fault> = self.faults.iter().filter(|f| f.key != "face").collect();
        if faults.is_empty() {
            return match self.state.as_str() {
                s if is_unread(s) => "not read".into(),
                s if s == fleetd_seats::state::ELSEWHERE => match &self.raw["told"] {
                    // One that said its session ended is all right: it says so beside its state.
                    _ if self.raw["asleep"].is_string() => String::new(),
                    told if told["fresh"] == true => String::new(),
                    told => told["when"].as_str().map_or_else(|| "not read from here".into(), esc),
                },
                s if is_inactive(s) => String::new(),
                _ => match self.unread().len() { n if n > 3 => format!("{n} signs not read"), _ => String::new() },
            };
        }
        let said = |f: &Fault| format!(r#"<span class="{}">{}</span>"#, f.tone, esc(&f.words));
        let more = |from: usize, class: &str| faults.get(from..).filter(|rest| !rest.is_empty()).map_or_else(String::new, |rest| format!(
            r#" <span class="mo{class}" title="{}">+{}</span>"#, esc(&rest.iter().map(|f| f.words.as_str()).collect::<Vec<_>>().join(", ")), rest.len()));
        // A fault is never cut: the second stands only where both fit, and a narrow screen (console_seats.css) counts it instead.
        match faults.get(1).filter(|second| faults[0].words.chars().count() + second.words.chars().count() <= TWO_FAULTS) {
            Some(second) => format!(r#"{}<span class="w2"> · {}{}</span>{}"#, said(faults[0]), said(second), more(2, ""), more(1, " w1")),
            None => format!("{}{}", said(faults[0]), more(1, "")),
        }
    }
}

/// The most letters of two faults side by side in the last column of a wide screen.
const TWO_FAULTS: usize = 40;

fn is_left_out(st: &str) -> bool { st_in(st, &["archived", "gone", "retired"]) }

pub(crate) fn agents_of(records: &[Value]) -> impl Iterator<Item = &Value> {
    records.iter().filter(|r| !r["state"].as_str().is_some_and(is_left_out))
}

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
    last_why: String,
    can: String,
    can_text: String,
    can_end: Option<i64>,
    running: Option<u64>,
    cap: Option<u64>,
    kids: Option<u64>,
    agents_why: Option<String>,
    ordinary: Vec<TeamAgent>,
    swarms: BTreeMap<String, Vec<TeamAgent>>,
    spark: String,
    faults: Vec<Fault>,
}

fn extract_cap_dot(r: &Value, key: &'static str, label: &'static str) -> DotReading {
    let raw = r.get("dots").and_then(|d| {
        d.get(key).or_else(|| d.as_array().and_then(|a| a.iter().find(|e| e.get("key").and_then(Value::as_str) == Some(key))))
    }).or_else(|| r.get("capabilities").and_then(|c| c.get(key)));
    match raw {
        Some(Value::String(s)) => DotReading { key, label, dot: verdict_dot(s), reading: s.clone(), age_s: None },
        Some(Value::Object(o)) => {
            let v = o.get("verdict").and_then(Value::as_str).unwrap_or("");
            let d = o.get("dot").and_then(Value::as_str).map(norm_dot).unwrap_or_else(|| verdict_dot(v));
            let rd = opt_str(o, "reading").unwrap_or(if v.is_empty() { "not read" } else { v });
            let age_s = o.get("age_s").and_then(as_u64);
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
        if let Some(c) = caps.iter().find(|c| c.key == key) {
            if key != "hooks" && matches!(c.dot, "bad" | "warn") && dot_order(c.dot) < dot_order(dot) {
                return DotReading { key, label, dot: c.dot, reading: c.reading.clone(), age_s: c.age_s.or(age_s) };
            }
            return DotReading { key, label, dot, reading: detail, age_s: age_s.or(c.age_s) };
        }
        return DotReading { key, label, dot, reading: detail, age_s };
    }
    if let Some(c) = caps.iter().find(|c| c.key == key && key != "hooks") {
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
    let withheld = crate::signed::withheld(data);

    let mut caps: Vec<DotReading> = CAPABILITIES.iter().map(|&(k, lab)| extract_cap_dot(r, k, lab)).collect();
    let mut eleven: Vec<DotReading> = ELEVEN_DOTS.iter().map(|&(k, lab)| extract_trait_dot(r, k, lab, &caps, withheld)).collect();
    // What the reader marks as a standing choice (seat_card::badge_standing) asks nothing of anybody: no fault, only told.
    // One its program does not have (seat_card::badge_absent) is said as that.
    for d in eleven.iter_mut().chain(&mut caps) {
        let key = d.key;
        let says = |flag: &str| ["traits", "dots"].iter().any(|of| r[of][key][flag] == true);
        if says("absent") { d.dot = "absent"; } else if d.dot != "ok" && says("standing") { d.dot = "standing"; }
    }

    let last_age = r.get("last_turn_age").and_then(as_u64)
        .or_else(|| r.get("age_s").and_then(as_u64))
        .or_else(|| r.get("updated").and_then(epoch_secs).map(|t| age_since(now_s, t)));
    let (last_raw, last_why) = (pick(r, &["last_turn"]), pick(r, &["last_turn_why"]));
    let last_str = if let Some(a) = last_age { format!("{} ago", ago_words(a)) }
        else if !last_raw.is_empty() { last_raw }
        else if down && last_why.is_empty() { state.to_ascii_lowercase() }
        else { "-".into() };

    let (can, can_text, can_end) = match r.get("can_work") {
        Some(Value::Object(o)) => (
            o.get("verdict").and_then(Value::as_str).unwrap_or("unknown").to_owned(),
            o.get("text").and_then(Value::as_str).unwrap_or("").to_owned(),
            o.get("end").and_then(Value::as_i64),
        ),
        Some(Value::String(s)) if !s.is_empty() => (s.clone(), pick(r, &["can_work_text"]), r.get("can_work_end").and_then(Value::as_i64)),
        _ => ("unknown".into(), "hold state not read".into(), None),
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

    let unanswered = unanswered_lately(r);
    let until = can_end.map_or_else(String::new, |t| format!(" until {}", local_clock(t, zone)));
    // A test seat owes no face, no standing room, no mood: the signs that ask it to complete itself are skipped (item 66).
    let test = match r.as_object() { Some(o) => fleetd_seats::record::is_test_seat(o), None => false };
    // A guest asleep has nothing for anybody to do.
    let faults = if r["asleep"].is_string() { Vec::new() } else { faults_of(&state, &reason, (&can, until), (&eleven, &caps), unanswered, r["silent"].as_str(), test) };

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
        last_why,
        can,
        can_text,
        can_end,
        running: r.get("running").and_then(as_u64),
        cap: r.get("cap").and_then(as_u64),
        kids: r.get("children").or_else(|| r.get("live_children")).and_then(as_u64),
        agents_why,
        ordinary,
        swarms,
        spark,
        faults,
    }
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
/// A stuck agent's line: one whose account is out, or that is down, says that word and no "Stuck".
pub(crate) fn stuck_said(why: &str) -> String {
    if let Some(rest) = why.strip_prefix("walled") { return format!("Walled{rest}"); }
    match why.strip_prefix("down") { Some(rest) => format!("Down{rest}"), None => format!("Stuck: {why}") }
}

fn stuck_why(r: &AgentRow<'_>, zone: &fleetd_infra::time::Zone) -> Option<String> {
    // What this box cannot see of a seat on another computer is no trouble of the seat's.
    if r.state == fleetd_seats::state::ELSEWHERE {
        return None;
    }
    if is_proven_down(&r.state) {
        let word = fleetd_seats::state::shown(&r.state).to_ascii_lowercase();
        return Some(if r.reason.is_empty() { word } else { format!("{word}: {}", clip(&r.reason, 80)) });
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
        1 => Some("a helper running, its task not named".to_owned()),
        n => Some(format!("{n} helpers running, their tasks not named")),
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
        heard: match r.raw["asleep"].as_str() {
            Some(asleep) if r.state == fleetd_seats::state::ELSEWHERE => format!("{asleep}; {}", r.reason),
            _ if r.state == fleetd_seats::state::ELSEWHERE => r.reason.clone(),
            _ => String::new(),
        },
        doing,
        said: r.raw.get("said").unwrap_or(&Value::Null),
        helpers: match (r.running, r.cap) {
            (Some(run), Some(cap)) => helpers_of(run, cap),
            (Some(run), None) => run.to_string(),
            _ => r.kids.map_or_else(|| "not read".into(), |n| n.to_string()),
        },
        places: None,
        model: if is_known(&r.model) { &r.model } else { "" },
        last: if r.last_str == "-" { "not read".into() } else { r.last_str.clone() },
    }
}

/// Helpers running against the seat's limit. More than the limit reads "16 of 13", which the table draws in amber.
fn helpers_of(run: u64, cap: u64) -> String { format!("{run} of {cap}") }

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
    // A visitor reads the count and the state, never the line's words: "failed for 5 agents. Sign in to read why."
    let seats = check.get("seats").and_then(Value::as_u64).unwrap_or(agents.len() as u64);
    let (what, after) = if data.facts.contains_key("hidden") {
        // The record's `line` is gone by now (it is words): the visitor reads the count and the state, never its reason.
        let counted = if seats > 0 { format!("for {} agent{}", seats, if seats == 1 { "" } else { "s" }) } else { "its counts are not read".to_owned() };
        (counted, " Sign in to read why.".to_owned())
    } else {
        (opt_str(check, "line").unwrap_or("counts not read").to_owned(), if agents.is_empty() { String::new() } else { format!(" Look at: {}.", esc(&agents.join(", "))) })
    };
    let _ = write!(
        out,
        r#"<p class="sub">Daily memory check{}: {}{} {}.{}</p>"#,
        num("at").map_or_else(String::new, |at| format!(", {}", local_time_html(at as i64, zone))),
        if late { pill("bad", "late") + " " } else { String::new() },
        pill(class, word),
        esc(&what),
        after,
    );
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
            Some(why) => ("bad", stuck_said(why)),
            None => (if st_in(&r.state, &["working"]) { "ok" } else { "" }, String::new()),
        };
        let (said, age, own) = look_seats::words(line.said, line.face, now_s, 140);
        let said = if own { format!("\u{201c}{said}\u{201d} {age}") } else { String::new() };
        // A turn that has written nothing for ten minutes is still work, and says so.
        let said_state = fleetd_seats::state::shown(line.state);
        let state = match (tone, r.raw.get("last_turn_age").and_then(as_u64)) {
            ("ok", Some(age)) if age >= 600 => format!("{said_state}, nothing written for {}", line.last.trim_end_matches(" ago")),
            ("ok", _) => said_state.to_owned(),
            _ if !line.heard.is_empty() => format!("{said_state}, {}", line.heard),
            _ => format!("{said_state}, last turn {}", line.last),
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
    let mut setup = String::new();
    let _ = write!(setup, r#"<p class="sub">last 24 h <span class="sp">{}</span></p>"#, esc(&r.spark));
    draw_agent_body(r, &mut setup);
    let lane = if hand.can_dm { (reads.lane)(&r.seat) } else { Value::Null };
    let mut about = String::new();
    draw_about(r, hand, zone, reads, now_s, &mut about);
    out.push_str(&look_seats::pane(&agent_line(r, (String::new(), false), zone), &about, &work, &lane, &setup, now_s, hand));
}

/// The three presses over the table, each the rows it lists. "archived" is a fourth list, from the line under the table.
const SHOWS: [(&str, &str); 3] = [("active", "Active this hour"), ("help", "Needs help"), ("all", "All")];

/// The table's columns: key, name, what the press on it sorts by.
const COLUMNS: [(&str, &str, &str); 7] = [
    ("mood", "Mood", "unhappiest first"), ("agent", "Agent", "by name"), ("state", "State", "stuck first, then burning"),
    ("helpers", "Helpers", "most first"), ("project", "Project", "by name"), ("last", "Last turn", "newest first"),
    ("wrong", "Not all right", "worst first"),
];

/// What the reader chose, as the address has it. The three tabs this table took the place of, and a filter named alone, lead
/// to the list that holds what they showed.
struct Choice { show: String, sort: String, turned: bool, project: String, state: String, q: String }

impl Choice {
    fn of(query: &Map<String, Value>) -> Self {
        let (tab, group) = (qstr(query, "tab"), qstr(query, "group"));
        let named = ["state", "project", "group", "q", "page"].iter().any(|k| qopt(query, k).is_some());
        let show = match qstr(query, "show") {
            s if s == "archived" || SHOWS.iter().any(|(k, _)| *k == s) => s,
            _ if qstr(query, "all") == "1" || is_left_out(&qstr(query, "state")) => "archived".into(),
            _ if matches!(tab.as_str(), "all" | "setup") || (named && tab != "now") => "all".into(),
            _ => "active".into(),
        };
        let sort = [qstr(query, "sort"), group].into_iter().find(|s| COLUMNS.iter().any(|(k, ..)| k == s))
            .unwrap_or_else(|| if show == "active" { "state" } else { "wrong" }.into());
        Self { show, sort, turned: qstr(query, "turn") == "1", project: qstr(query, "project"), state: qstr(query, "state"), q: qstr(query, "q") }
    }
    /// The address of the same table with another list or order.
    fn href(&self, show: &str, sort: &str, turned: bool) -> String {
        let mut to = format!("?show={show}&sort={sort}");
        if turned { to.push_str("&turn=1"); }
        for (k, v) in [("project", &self.project), ("state", &self.state), ("q", &self.q)] { if !v.is_empty() { let _ = write!(to, "&{k}={}", qenc(v)); } }
        to
    }
    fn finds(&self, r: &AgentRow<'_>) -> bool {
        let (q, project) = (self.q.to_ascii_lowercase(), if r.project.is_empty() { NO_PROJECT } else { &r.project });
        (self.state.is_empty() || r.state.eq_ignore_ascii_case(&self.state) || r.word().eq_ignore_ascii_case(&self.state))
            && (self.project.is_empty() || project.eq_ignore_ascii_case(&self.project))
            && (q.is_empty() || format!("{} {} {} {} {} {}", r.seat, r.project, r.family, r.model, r.program, r.word()).to_ascii_lowercase().contains(&q))
    }
}

/// Whether `show` lists this agent. The count on a press and the rows under it both ask here.
fn is_shown(r: &AgentRow<'_>, show: &str) -> bool {
    match show {
        "archived" => is_left_out(&r.state),
        _ if is_left_out(&r.state) => false,
        "active" => r.active_now() || r.restarts(),
        "help" => r.needs_help(),
        _ => true,
    }
}

/// A row's place under one column, smallest first; None is not read, and stands last whichever way the column is turned.
fn sort_key(r: &AgentRow<'_>, sort: &str) -> Option<(u64, String)> {
    let age = r.raw.get("last_turn_age").or_else(|| r.raw.get("age_s")).and_then(as_u64);
    let count = |n: u64| (u64::MAX - n, String::new());
    match sort {
        "mood" => r.raw["mood"]["level"].as_u64().map(|l| (l, String::new())),
        "agent" => Some((0, r.seat.to_ascii_lowercase())),
        "helpers" => r.running.or(r.kids).map(count),
        "project" => (!r.project.is_empty()).then(|| (0, r.project.to_ascii_lowercase())),
        "last" => age.map(|a| (a, String::new())),
        "wrong" => r.faults.first().map(|f| (if f.tone == "bad" { 1000 } else { 2000 } - r.faults.iter().filter(|g| g.tone == f.tone).count() as u64, String::new()))
            .or_else(|| (!is_unread(&r.state)).then(|| (3000 + u64::from(is_inactive(&r.state)), String::new()))),
        _ => (!is_unread(&r.state)).then(|| (if matches!(r.word(), "Stuck" | "Walled") { 0 } else { 1 + seat_order(&r.state) as u64 }, String::new())),
    }
}

/// The one table of agents: three presses with their counts, the project and Find beside them, and a row for each agent of
/// the list chosen. Every name of a column sorts all of them here, on the server.
fn draw_agents(data: &PageData, all: &[AgentRow<'_>], (hand, query): (Hand<'_>, &Map<String, Value>), now_s: f64, out: &mut String) {
    let mut on = Choice::of(query);
    // With nobody at work, the page he opened without a choice shows everybody rather than an empty list.
    if on.show == "active" && qopt(query, "show").is_none() && !all.iter().any(AgentRow::active_now) { on.show = "all".into(); }
    let found: Vec<&AgentRow<'_>> = all.iter().filter(|r| on.finds(r)).collect();
    let mut rows: Vec<(Option<(u64, String)>, &AgentRow<'_>)> = found.iter().filter(|r| is_shown(r, &on.show)).map(|r| (sort_key(r, &on.sort), *r)).collect();
    rows.sort_by(|(a, x), (b, y)| {
        let by = a.cmp(b);
        a.is_none().cmp(&b.is_none()).then(if on.turned { by.reverse() } else { by })
            .then_with(|| sort_key(x, "state").cmp(&sort_key(y, "state"))).then_with(|| sort_key(x, "last").cmp(&sort_key(y, "last"))).then_with(|| x.seat.cmp(&y.seat))
    });

    out.push_str(r#"<div class="ag-bar"><div class="chips">"#);
    for (show, label) in SHOWS.into_iter().chain((on.show == "archived").then_some(("archived", "Archived"))) {
        let _ = write!(
            out, r#"<a class="pill{}"{} href="{}">{label} <b>{}</b></a>"#,
            if on.show == show { " ok" } else { "" }, if on.show == show { r#" aria-current="true""# } else { "" },
            esc(&on.href(show, &on.sort, on.turned)), found.iter().filter(|r| is_shown(r, show)).count(),
        );
    }
    if !on.state.is_empty() {
        let _ = write!(out, r#"<a class="pill" title="Show every state" href="{}">only {} &times;</a>"#, esc(&Choice { state: String::new(), project: on.project.clone(), q: on.q.clone(), show: String::new(), sort: String::new(), turned: false }.href(&on.show, &on.sort, on.turned)), esc(fleetd_seats::state::shown(&on.state)));
    }
    let _ = write!(out, r#"</div><form class="ag-find" method="get" action="/seats"><input type="hidden" name="show" value="{}">"#, esc(&on.show));
    if on.turned { out.push_str(r#"<input type="hidden" name="turn" value="1">"#); }
    if !on.state.is_empty() { let _ = write!(out, r#"<input type="hidden" name="state" value="{}">"#, esc(&on.state)); }
    let projects: BTreeSet<&str> = all.iter().filter(|r| !is_left_out(&r.state)).map(|r| if r.project.is_empty() { NO_PROJECT } else { r.project.as_str() }).collect();
    out.push_str(r#"<select name="project" aria-label="Project"><option value="">All projects</option>"#);
    for p in projects { let _ = write!(out, r#"<option{}>{}</option>"#, if p.eq_ignore_ascii_case(&on.project) { " selected" } else { "" }, esc(p)); }
    // Where a narrow screen has no column heads to press (console_seats.css), this list orders the table.
    out.push_str(r#"</select><select class="by" name="sort" aria-label="Sort by">"#);
    for (key, label, _) in COLUMNS { let _ = write!(out, r#"<option value="{key}"{}>Sort: {}</option>"#, if on.sort == key { " selected" } else { "" }, label.to_lowercase()); }
    let _ = write!(out, r#"</select><input name="q" value="{}" placeholder="Find an agent" aria-label="Find an agent"><button type="submit" class="pill">Find</button></form></div>"#, esc(&on.q));
    if let Some(why) = opt_str(&data.facts, "memos_why") {
        let _ = write!(out, r#"<p class="notice warn">Helpers and their limits did not read: {}.</p>"#, esc(why));
    }

    const PAGE: usize = 100;
    let pages = rows.len().div_ceil(PAGE).max(1);
    let page = qstr(query, "page").parse::<usize>().unwrap_or(0).min(pages - 1);
    if rows.is_empty() {
        let _ = write!(out, r#"<p class="sub">{}</p>"#, if on.show == "help" { "No agent needs help." } else { "No agent is in this list." });
    } else {
        out.push_str(r#"<div class="ag-list"><div class="agh">"#);
        for (key, label, says) in COLUMNS {
            let chosen = on.sort == key;
            let _ = write!(
                out, r#"<span{}{}><a href="{}" title="Sort: {says}">{label}</a></span>"#,
                if key == "project" { r#" class="project""# } else { "" },
                if chosen { format!(r#" aria-sort="{}""#, if on.turned { "descending" } else { "ascending" }) } else { String::new() },
                esc(&on.href(&on.show, key, chosen && !on.turned)),
            );
        }
        out.push_str("</div>");
        for (_, r) in rows.iter().skip(page * PAGE).take(PAGE) { draw_agent_item(r, out); }
        out.push_str("</div>");
    }
    let mut foot: Vec<String> = Vec::new();
    for (to, word) in [(page.wrapping_sub(1), "Previous 100"), (page + 1, "Next 100")] {
        if to < pages { foot.push(format!(r#"<a href="{}&amp;page={to}">{word}</a>"#, esc(&on.href(&on.show, &on.sort, on.turned)))); }
    }
    let silent = found.iter().filter(|r| !is_left_out(&r.state) && is_unread(&r.state)).count();
    if silent > 0 { foot.push(format!(r#"<a href="?show=all&amp;state=Not+read">{silent} not read</a>"#)); }
    let unread = found.iter().filter(|r| is_shown(r, &on.show) && !r.unread().is_empty()).count();
    if unread > 0 { foot.push(format!("some signs of {unread} agent{} did not read", if unread == 1 { "" } else { "s" })); }
    let gone = all.iter().filter(|r| is_left_out(&r.state)).count();
    if gone > 0 && on.show != "archived" { foot.push(format!(r#"<a href="?show=archived">{gone} archived, gone or retired</a>"#)); }
    let age_s = page_age_s(data);
    let read_at = UtcTimestamp::from_unix_parts(now_s as i64 - age_s as i64, 0).map_or_else(String::new, |at| at.format_utc_seconds());
    foot.push(format!(r#"read <time datetime="{read_at}">{} ago</time>"#, ago_words(age_s)));
    let _ = write!(out, r#"<p class="sub">{}</p>"#, foot.join(" · "));
    if hand.signed_in { out.push_str(&same_cli(&["fleet seat list --json"])); }
}

/// A mood on Home and on an agent's own page (from `roster::enrich_mood`): its face, and the reason the agent gave one press
/// away. One that is not now's is pale and says its age. No reading: an empty cell.
fn mood_face_cell(r: &Value) -> String {
    let m = &r["mood"];
    let face = m["face"].as_str().unwrap_or("");
    if m["level"].is_null() || face.is_empty() {
        if m["mood"] == "did not read" || m.get("unread").is_some() {
            return r#"<span class="mf u" title="did not read">?</span>"#.to_owned();
        }
        return r#"<span class="mf u" title="no reading: the seat has not checked in"></span>"#.to_owned();
    }
    let (word, said) = (m["mood"].as_str().unwrap_or(""), m["said"].as_str().unwrap_or(""));
    let ago = m["age_s"].as_u64().map(ago_words).unwrap_or_default();
    let old = old_mood(m);
    let (class, age) = if old { ("mf old", format!("<small>{ago}</small>")) } else { ("mf", String::new()) };
    let when = if ago.is_empty() { word.to_owned() } else { format!("{word}, {ago} ago") };
    if said.is_empty() || said == word {
        let title = if said.is_empty() || said == word { when } else { format!("{when}: {said}") };
        return format!(r#"<span class="{class}" title="{}">{}{age}</span>"#, esc(&title), esc(face));
    }
    format!(r#"<details class="{class}"><summary title="{0}" aria-label="Mood: {0}">{1}{age}</summary><p>{2}{0}: {3}</p></details>"#,
        esc(&when), esc(face), if old { "Old mood. " } else { "" }, esc(said))
}

/// Whether an agent was asked for its mood (every 3 h, `mood.` settings) and did not answer: only its age says so, and an
/// hour is left for the answer. A record without an age keeps the reader's own marks.
fn old_mood(m: &Value) -> bool { m["age_s"].as_u64().map_or(m["old"] == true || m["stale"] == true, |age| age > MOOD_OLD_S) }
/// Past this a mood is drawn pale.
const MOOD_OLD_S: u64 = 4 * 3600;

/// One agent as its row on this page reads it, for the voice line.
pub(crate) struct Seen { pub seat: String, pub word: String, pub project: String, pub machine: String, pub role: String, pub program: String, pub face: String, pub turn_s: Option<u64> }
pub(crate) fn seen(data: &PageData) -> Vec<Seen> {
    let (now_s, zone) = (now_unix_s(), fleetd_infra::time::Zone::local());
    agents_of(rows_of(data, "records")).map(|r| parse_agent_row(data, r, now_s, &zone)).map(|r| Seen {
        word: r.word().to_owned(), machine: r.raw["machine"].as_str().unwrap_or("").to_owned(), seat: r.seat, project: r.project, role: r.role, program: r.program, face: r.face,
        turn_s: r.raw.get("last_turn_age").and_then(as_u64),
    }).collect()
}

pub(crate) fn going_of(data: &PageData, seats: &[(String, bool)], places: &Map<String, Value>, statuses: impl FnOnce(&[(&str, &str, &str)]) -> Vec<Value>, zone: &fleetd_infra::time::Zone, global: &Path) -> Vec<look_home::Going> {
    let now_s = now_unix_s();
    let rows: Vec<Option<AgentRow<'_>>> = seats.iter().map(|(seat, _)| {
        rows_of(data, "records").iter().find(|r| pick(r, &["seat"]) == *seat).map(|r| parse_agent_row(data, r, now_s, zone))
    }).collect();
    let asked: Vec<(&str, &str, &str)> = seats.iter().zip(&rows).map(|((seat, _), r)| r.as_ref().map_or((seat.as_str(), "its program", ""), |r| (seat.as_str(), r.program.as_str(), r.face.as_str()))).collect();
    let said = statuses(&asked);
    let open_promises = crate::backing::read_cached_append_tail_bytes(
        &fleetd_infra::stepins::said_done_path(global),
        fleetd_infra::stepins::SAID_DONE_MAX_BYTES as usize,
    )
    .map(|(bytes, start)| fleetd_infra::stepins::fold_owner_promises_tail(&bytes, start, None, now_s))
    .unwrap_or_default();
    seats.iter().zip(&rows).zip(said).map(|(((seat, lane), row), said)| {
        let at = said["at"].as_f64();
        let words = said["status"].as_str().map(str::to_owned).or_else(|| crate::chat::answer_line(&serde_json::json!({"said": said})).map(|(line, _)| line));
        let promises = open_promises
            .get(seat)
            .map(|list| {
                list.iter()
                    .map(|p| (fleetd_infra::stepins::format_promise_age(p.age_s), p.sentence.clone()))
                    .collect()
            })
            .unwrap_or_default();
        look_home::Going {
            seat: seat.clone(),
            lane: *lane,
            mood: row.as_ref().map_or_else(|| mood_face_cell(&Value::Null), |r| mood_face_cell(r.raw)),
            age: at.filter(|_| words.is_some()).map(|at| ago_words((now_s - at).max(0.0) as u64)),
            words: words.unwrap_or_else(|| said["why"].as_str().unwrap_or("its words were not read").to_owned()),
            trouble: row.as_ref().and_then(|r| trouble_of(r, now_s, zone)),
            idle: row.as_ref().and_then(|r| look_seats::places(places.get(&r.seat)?, r.running, now_s, zone)).filter(|p| p.warn).map(|p| p.said),
            promises,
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
        if why.starts_with("walled") { return Some(stuck_said(why)); }
        return Some(format!("{}{}: {}", if down { "Down" } else { "Stuck" }, esc(&since), reason_html(why, 200)));
    }
    let m = &r.raw["mood"];
    let said = m["said"].as_str().filter(|s| !s.is_empty())?;
    let low = m["blocked"] == true || m["level"].as_u64().is_some_and(|l| l <= 2);
    // A reason from before its last start is no trouble of now.
    (low && !old_mood(m) && m["old"] != true).then(|| format!("{} since {}: {}", if m["blocked"] == true { "Stuck" } else { "Unhappy" }, m["at"].as_f64().map_or_else(|| "a time not read".to_owned(), clock), esc(said)))
}

/// One agent's row, which carries only what it shows closed. Opened, assets/console_parts.js asks the agent's own page for
/// [`draw_about`] and puts that under the row; without script its name leads to that page.
fn draw_agent_item(r: &AgentRow<'_>, out: &mut String) {
    let face = if r.face.is_empty() { String::new() } else { format!("<i>{}</i> ", esc(&r.face)) };
    let word = r.word();
    let over = matches!((r.running, r.cap), (Some(run), Some(cap)) if run > cap);
    // Only an agent that runs on another computer names one.
    let on = r.raw["machine"].as_str().map_or_else(String::new, |m| format!(" <small>on {}</small>", esc(m)));
    let _ = write!(
        out,
        r#"<details data-seat="{0}"><summary>{1}<span class="n">{face}<a href="?seat={8}"><b>{0}</b></a>{on}</span><span class="s{2}">{word}</span><span class="hp{3}">{4}</span><span class="pj">{5}</span><span class="lt">{6}</span><span class="wr">{7}</span></summary></details>"#,
        esc(&r.seat), mood_row_cell(&r.raw["mood"]),
        if word == "Burning" { " on" } else { "" },
        if over { " warn" } else { "" }, esc(&r.helpers()), esc(&r.project), esc(r.last_str.trim_end_matches(" ago")), r.wrong_cell(), qenc(&r.seat),
    );
}

/// What a press on an agent's row opens, and the top of its own page: what is wrong with its way out, its helpers, its work and
/// words, its mood, who it is, his acts. The row takes it from that page, so it is drawn once and under one rule of who may
/// read what: a visitor's read has no words in it by now (crate::signed), so what is left may stand.
fn draw_about(r: &AgentRow<'_>, hand: Hand<'_>, zone: &fleetd_infra::time::Zone, reads: &SeatsReads<'_>, now_s: f64, out: &mut String) {
    let _ = write!(out, r#"<div id="at-{}" class="at">"#, esc(&r.seat));
    draw_not_right(r, hand.signed_in, out);
    for d in r.eleven.iter().filter(|d| d.dot == "standing") {
        let _ = write!(out, r#"<p class="sub">Set so by choice, {}{}</p>"#, esc(d.label), if hand.signed_in { format!(": {}", esc(&clip(&d.reading, 160))) } else { ".".into() });
    }
    let absent: Vec<&str> = r.eleven.iter().filter(|d| d.dot == "absent").map(|d| d.label).collect();
    if !absent.is_empty() { let _ = write!(out, r#"<p class="sub">Not in this program: {}.</p>"#, esc(&absent.join(", "))); }
    let doing = if hand.signed_in { doing_now(r, &(reads.tasks)()) } else { (String::new(), false) };
    let line = Line { places: places_of(r, reads.places, now_s, zone), ..agent_line(r, doing, zone) };
    let _ = write!(out, r#"<p class="hl">{}{}</p>"#, if hand.signed_in { "" } else { "helpers " }, look_seats::helpers_cell(&line, hand));
    if let Some(why) = &r.agents_why {
        let _ = write!(out, "<p>helpers not read: {}</p>", esc(why.trim_start_matches("UNKNOWN: ")));
    } else if !r.ordinary.is_empty() {
        let _ = write!(out, "<p>{}</p>", r.ordinary.iter().map(helper_html).collect::<Vec<_>>().join(" · "));
    }
    if hand.signed_in {
        let (said, age, _) = look_seats::words(line.said, line.face, now_s, 160);
        let said = if said.contains("keeps no transcript") { "no transcript to read" } else { &said };
        let _ = write!(out, r#"<p>{}</p><p class="wd">{} <small>{}</small></p>"#, line.doing.0, esc(said), esc(&age));
    }
    // Why one that works does so is told by what it does; why one is down stands with the fault above.
    if !r.reason.is_empty() && !says_working(&r.state) && !(hand.signed_in && r.faults.iter().any(|f| f.why == r.reason)) { let _ = write!(out, "<p>{}</p>", reason_html(&r.reason, 160)); }
    let m = &r.raw["mood"];
    let (word, said) = (m["mood"].as_str().unwrap_or(""), m["said"].as_str().unwrap_or(""));
    let level = m["level"].as_u64().map(|l| format!("{l}/5"));
    if !word.is_empty() || level.is_some() {
        let told = [Some(word.to_owned()).filter(|w| !w.is_empty()), level, m["age_s"].as_u64().map(|a| format!("{} ago", ago_words(a))), old_mood(m).then(|| "not its mood of now".into())];
        let _ = write!(out, "<p>Mood: {}{}</p>", esc(&told.into_iter().flatten().collect::<Vec<_>>().join(", ")), if said.is_empty() || said == word { String::new() } else { format!(". {}", esc(said)) });
    }
    draw_mood_series_24h(m, !is_left_out(&r.state), zone, out);
    let mut who: Vec<String> = Vec::new();
    if !r.project.is_empty() { who.push(format!(r#"<a href="/projects?q={}">{}</a>"#, qenc(&r.project), esc(&r.project))); }
    if is_known(&r.role) { who.push(esc(&r.role)); }
    who.extend(match r.can.as_str() {
        "ok" => None,
        "unknown" => (!r.can_text.is_empty()).then(|| "its allowance was not read".to_owned()),
        _ if r.answers => None,
        can => {
            let said = match can { "walled" => "its account is out of allowance", "refused" => "its account is refused", other => other };
            let until = r.can_end.map_or_else(String::new, |end| format!(" until {}", local_time_html(end, zone)));
            Some(format!("{}{until}{}", esc(said), if r.can_text.is_empty() { String::new() } else { format!(" ({})", esc(&clip(&r.can_text, 70))) }))
        }
    });
    match r.behind {
        Some(None) => who.push("its folder was not read".into()),
        Some(Some(n)) if n > 0 => who.push(format!("its folder is {n} change{} behind the main line", if n == 1 { "" } else { "s" })),
        _ => {}
    }
    if !who.is_empty() { let _ = write!(out, r#"<p class="sub">{}</p>"#, who.join(" · ")); }
    draw_row_acts(r, hand, out);
    out.push_str("</div>");
}

/// Whether a record's word says something: what is not known is left out of a list, never named there.
fn is_known(word: &str) -> bool { !word.is_empty() && !word.eq_ignore_ascii_case("unknown") }

/// The table's mood: its face and age in one line. Pale once it was asked ([`old_mood`]) and gave no answer, as the title says.
fn mood_row_cell(m: &Value) -> String {
    let face = m["face"].as_str().unwrap_or("");
    if m["level"].is_null() || face.is_empty() {
        if m["mood"] == "did not read" || m.get("unread").is_some() {
            return r#"<span class="mf u" title="did not read">?</span>"#.to_owned();
        }
        return r#"<span class="mf"></span>"#.to_owned();
    }
    let ago = m["age_s"].as_u64().map(ago_words).unwrap_or_default();
    let (class, title) = if old_mood(m) { ("mf old", format!("Asked again and gave no answer. {ago} ago: {}", m["mood"].as_str().unwrap_or("")))} else { ("mf", format!("{}, {ago} ago", m["mood"].as_str().unwrap_or(""))) };
    format!(r#"<span class="{class}" title="{}">{} <small>{}</small></span>"#, esc(&title), esc(face), esc(&ago))
}

fn draw_mood_series_24h(m: &Value, present: bool, zone: &fleetd_infra::time::Zone, out: &mut String) {
    let unread = m.get("unread").is_some() || m["mood"] == "did not read";
    let Some(all) = m.get("series_24h").and_then(Value::as_array).filter(|a| !a.is_empty()) else {
        if unread {
            out.push_str(r#"<p class="sub mood-24h">Mood, last 24 h: did not read</p>"#);
        } else if present {
            out.push_str(r#"<p class="sub mood-24h">Mood, last 24 h: no check-in</p>"#);
        }
        return;
    };
    const CAP: usize = 24;
    let total = all.len();
    let shown = &all[total.saturating_sub(CAP)..];
    let count_label = if total > CAP { format!("last {CAP} of {total}") } else { total.to_string() };
    let items: Vec<String> = shown.iter().map(|e| {
        let face = e["face"].as_str().unwrap_or("");
        let word = e["word"].as_str().or_else(|| e["mood"].as_str()).unwrap_or("");
        let rating = e["rating"].as_u64().or_else(|| e["level"].as_u64());
        let said = e["said"].as_str().unwrap_or("");
        let clock = e["at"].as_f64().map(|at| local_clock(at as i64, zone))
            .or_else(|| e["age_s"].as_u64().map(|a| format!("{} ago", ago_words(a))))
            .unwrap_or_default();
        let mut title_bits = Vec::new();
        if !word.is_empty() { title_bits.push(word.to_owned()); }
        if let Some(r) = rating { title_bits.push(format!("{r}/5")); }
        if !clock.is_empty() { title_bits.push(clock.clone()); }
        let mut title = title_bits.join(", ");
        if !said.is_empty() && said != word {
            if !title.is_empty() { title.push_str(": "); }
            title.push_str(said);
        }
        let rate = rating.map_or_else(String::new, |r| format!(" {r}/5"));
        let when = if clock.is_empty() { String::new() } else { format!(" <small>{}</small>", esc(&clock)) };
        format!(r#"<span title="{}">{}{rate}{when}</span>"#, esc(&title), esc(face))
    }).collect();
    let tail = if unread { " · check-in file did not read" } else { "" };
    let _ = write!(out, r#"<p class="sub mood-24h">Mood, last 24 h ({count_label}): {}{tail}</p>"#, items.join(" · "));
}

fn draw_mood_day(data: &PageData, reads: &SeatsReads<'_>, now_s: f64, out: &mut String) {
    let Some(day) = data.facts.get("mood_day").and_then(Value::as_object) else { return };
    let (rated, fives, checkins, unhappy, seats, no_checkin, unread) = (
        day.get("rated").and_then(as_u64).unwrap_or(0),
        day.get("fives").and_then(as_u64).unwrap_or(0),
        day.get("checkins").and_then(as_u64).unwrap_or(0),
        day.get("unhappy").and_then(as_u64).unwrap_or(0),
        day.get("seats").and_then(as_u64).unwrap_or(0),
        day.get("no_checkin").and_then(as_u64).unwrap_or(0),
        day.get("unread").and_then(as_u64).unwrap_or(0),
    );
    if seats == 0 && checkins == 0 && unhappy == 0 { return; }
    let ratings = if checkins == 0 {
        if unread > 0 { "did not read".to_owned() } else { "no check-in".to_owned() }
    } else if rated > 0 {
        let pct = ((fives as f64 / rated as f64) * 100.0).round() as u64;
        format!("{fives} of {rated} ratings were 5 ({pct}%)")
    } else {
        format!("{checkins} check-in{}, none rated", if checkins == 1 { "" } else { "s" })
    };
    let mut parts = vec![ratings];
    if seats > 0 {
        if unread > 0 {
            if no_checkin > 0 {
                parts.push(format!("{no_checkin} of {seats} gave none, {unread} did not read"));
            } else {
                parts.push(format!("{unread} of {seats} did not read"));
            }
        } else {
            parts.push(format!("{no_checkin} of {seats} gave none"));
        }
    }
    let sad = if unhappy > 0 {
        let fallback = day.get("longest_unhappy_s").and_then(as_u64);
        let tail = match day.get("unhappy_seats").and_then(Value::as_array).filter(|a| !a.is_empty()) {
            Some(list) => match (reads.open_rows)() {
                Some(Ok(rows)) => {
                    let by_id: std::collections::BTreeMap<String, &Map<String, Value>> = rows.iter()
                        .filter_map(|v| v.as_object().and_then(|o| o.get("id").and_then(Value::as_str).map(|id| (id.to_owned(), o))))
                        .collect();
                    let longest_unhelped = list.iter().filter_map(|entry| {
                        let seat = entry.get("seat").and_then(Value::as_str)?;
                        let since = entry.get("since").and_then(Value::as_f64)?;
                        fleetd_seats::moodsub::owned_for_seat(&by_id, seat)
                            .is_none()
                            .then(|| (now_s - since).max(0.0) as u64)
                    }).max();
                    match longest_unhelped {
                        Some(s) => format!(" (longest {} without help)", ago_words(s)),
                        None => " (all helped)".to_owned(),
                    }
                }
                Some(Err(_)) => fallback.map_or_else(|| " (help unread)".to_owned(), |s| format!(" (longest {} · help unread)", ago_words(s))),
                None => fallback.map_or_else(String::new, |s| format!(" (longest {} without help)", ago_words(s))),
            },
            None => fallback.map_or_else(String::new, |s| format!(" (longest {} without help)", ago_words(s))),
        };
        format!(r#"<b class="bad">{unhappy} unhappy now</b>{tail}"#)
    } else {
        "0 unhappy now".to_owned()
    };
    parts.push(sad);
    let _ = write!(out, r#"<p class="sub">Mood, last 24 h: {}</p>"#, parts.join(" · "));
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

/// The rest of an agent's record, on its own page only: its program, account folder and place, its sensors, swarms, processes.
fn draw_agent_body(r: &AgentRow<'_>, out: &mut String) {
    let mut bits: Vec<String> = [&r.family, &r.model, &r.program, &r.window].into_iter().filter(|s| is_known(s)).map(|s| esc(s)).collect();
    if let Some(harness) = r.raw["harness"].as_str().filter(|h| is_known(h) && *h != r.program) { bits.push(format!("its record names another program, {}", esc(harness))); }
    if is_known(&r.provider) && r.provider != r.family { bits.push(esc(&r.provider)); }
    if r.baseload { bits.push("baseload".into()); }
    if is_known(&r.cred_home) { bits.push(esc(&r.cred_home)); }
    if !r.folder.is_empty() && r.folder != r.cred_home { bits.push(free_text(&r.folder)); }
    if !r.reason.is_empty() && says_working(&r.state) { bits.push(reason_html(&r.reason, 120)); }
    if r.held && !r.answers { bits.push("held".into()); }
    // The seat's land share over the window (crate::land_share::card_field), on the rows of seats the door decided for.
    if let Some(lands) = r.raw["lands"]["text"].as_str() { bits.push(esc(lands)); }
    if r.can == "unknown" && !r.can_text.is_empty() { bits.push(esc(&clip(&r.can_text, 50))); }
    if !r.last_why.is_empty() { bits.push(esc(&clip(&r.last_why, 50))); }
    let _ = write!(out, "<p>{}</p>", bits.join(" · "));
    draw_sensors(r, out);
    if !r.swarms.is_empty() {
        let said: Vec<String> = r.swarms.iter().map(|(id, ags)| format!("<b>swarm {}</b> ({} agents: {})", esc(id), ags.len(), ags.iter().map(helper_html).collect::<Vec<_>>().join("; "))).collect();
        let _ = write!(out, "<p>{}</p>", said.join(" · "));
    }
    draw_processes(r, out);
}

fn helper_html(a: &TeamAgent) -> String { format!("<b>{}</b> <small>{}, {} ago</small>", esc(&a.label), esc(&a.kind), ago_words(a.age_s)) }

/// What to do about a fault. Each names a press on the agent's page or the one command that writes the thing.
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
        "down" => "Press Resume: it goes on where it left off.",
        "signin" => "Sign its account in, under Capacity, Accounts.",
        "wall" => "It goes on when its allowance is back, or on another account: Capacity, Accounts.",
        "stuck" => "Read its last words, then write to it or relaunch it.",
        "code_mode" => "It works, with single calls in place of Code Mode. Relaunch it to have Code Mode back.",
        _ => "Relaunch it: a start runs the installed version.",
    }
}

/// Everything on an agent's one list of faults, worst first: what it is, what to do, and for a reader who may see it the
/// whole reading.
fn draw_not_right(r: &AgentRow<'_>, readings: bool, out: &mut String) {
    for f in &r.faults {
        let why = if readings && !f.why.is_empty() { format!(" <small>{}</small>", esc(&f.why)) } else { String::new() };
        let _ = write!(out, r#"<p><b class="{}">{}.</b> {}{why}</p>"#, f.tone, esc(&f.words), esc(f.advice));
    }
}

fn draw_sensors(r: &AgentRow<'_>, out: &mut String) {
    out.push_str("<p>");
    // All 9 capabilities + Memory carry + any non-green extra traits.
    let mut first_dot = true;
    let mut write_dot = |d: &DotReading, max_rd: usize| {
        let age = d.age_s.map_or_else(String::new, |a| format!(" {}", ago_words(a)));
        if !first_dot { out.push_str(" · "); }
        first_dot = false;
        let rd = clip(&d.reading, max_rd);
        match d.dot {
            "absent" => { let _ = write!(out, "{}: not in this program", esc(d.label)); }
            "bad" => { let _ = write!(out, r#"<b class="r">{}: {}{age}</b>"#, esc(d.label), esc(&rd)); }
            "warn" => { let _ = write!(out, r#"<b class="y">{}: {}{age}</b>"#, esc(d.label), esc(&rd)); }
            "unknown" => { let _ = write!(out, "{}: {}{age}", esc(d.label), esc(if matches!(rd.as_str(), "not read" | "unknown") { "—" } else { &rd })); }
            _ => { let _ = write!(out, "{}: {}{age}", esc(d.label), esc(&rd)); }
        }
    };
    let max_bad = 96;
    if let Some(carry) = r.eleven.iter().find(|d| d.key == "carry") {
        write_dot(carry, if carry.dot == "ok" { 56 } else { 80 });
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
        } else if matches!(d.key, "hooks" | "rules" | "skills" | "mcps") && !matches!(d.dot, "ok" | "absent") {
            if let Some(c) = r.caps.iter().find(|c| c.key == d.key) {
                if c.dot != "unknown" && c.reading != d.reading {
                    write_dot(d, max_bad);
                }
            }
        }
    }
    out.push_str("</p>");
}

fn draw_processes(r: &AgentRow<'_>, out: &mut String) {
    match r.raw.get("processes") {
        Some(Value::Array(arr)) if !arr.is_empty() => {
            let mut lis = String::new();
            for node in arr { process_li(node, &mut lis, 0); }
            let _ = write!(out, r#"<div class="ag-proc"><ul>{lis}</ul></div>"#);
        }
        Some(Value::String(txt)) if !txt.is_empty() => {
            let _ = write!(out, r#"<div class="ag-proc"><ul><li>{}</li></ul></div>"#, esc(txt));
        }
        _ => {}
    }
}

/// The agent's own page, and the owner's acts on it, only for a reader who may act (never widen console.write_routes for it).
fn draw_row_acts(r: &AgentRow<'_>, hand: Hand<'_>, out: &mut String) {
    if r.seat.is_empty() { return; }
    let _ = write!(out, r#"<p class="ag-act"><a href="?seat={}">Open its page</a>{}"#, qenc(&r.seat), look_seats::acts(&r.seat, &r.state, r.held || r.can == "resting", hand));
    if hand.door.is_some() {
        let _ = write!(out, r#"<a href="?seat={0}&amp;action=rename#rename">Rename</a><a href="?seat={0}&amp;action=more#act">More</a>"#, qenc(&r.seat));
    }
    out.push_str("</p>");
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

    // One reading of the system's zone for the page: each is a file read. The window's ends read in it too, the same
    // clock the rows keep.
    let zone = fleetd_infra::time::Zone::local();
    let window_at = |raw: &str| -> String {
        epoch_secs(&Value::from(raw)).map_or_else(|| esc(raw), |at| look_feed::stamp(at, now_unix_s(), &zone))
    };
    let span = format!(
        "{} .. {}",
        window_at(opt_str(&data.facts, "from").unwrap_or(&since)),
        window_at(opt_str(&data.facts, "until_ts").unwrap_or(if until.is_empty() { "now" } else { until.as_str() })),
    );
    out.push_str(&strip);
    let _ = write!(out, r#"<p class="meta">{span}; read {} ago</p>"#, ago_words(age_s));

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

    let agents = filtered.iter().filter(|r| !r.seat.is_empty() && r.seat != "bones").map(|r| r.seat).collect::<BTreeSet<_>>().len();
    let _ = write!(out, r#"<div class="stats"><b>{}</b> events from <b>{agents}</b> agent{}</div>"#, filtered.len(), if agents == 1 { "" } else { "s" });

    if !all_seats.is_empty() {
        let mut seats = chip(seat.is_empty(), &trace_href(&since, &until, "", &cat, on, None), "All seats");
        for name in &all_seats { seats.push_str(&chip(seat == *name, &trace_href(&since, &until, name, &cat, on, None), name)); }
        out.push_str(&crate::look::pick("Agent", if seat.is_empty() { "all" } else { &seat }, &seats, false));
    }

    // The kinds the window counts under the seat chosen, by the same names the stats line gives them: a kind with no
    // row is never offered.
    let mut counted: BTreeSet<&str> = BTreeSet::new();
    for r in all_rows.iter().filter(|r| seat.is_empty() || r.seat == seat) {
        if !r.cat.is_empty() { counted.insert(r.cat); }
    }
    let _ = write!(out, r#"<div class="chips">{}"#, chip(cat.is_empty(), &trace_href(&since, &until, &seat, "", on, None), "All kinds"));
    for c in counted {
        out.push_str(&chip(cat == c, &trace_href(&since, &until, &seat, c, on, None), c));
    }
    out.push_str("</div>");

    let suf = if cat.is_empty() { String::new() } else { format!(" for category {}", esc(&cat)) };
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
    // Not the bare tab name: console.js takes "#rows" for a chat's messages and scrolls to their end.
    out.push_str(&look::sheet(&format!("trace-{on}"), &body));
    out.push_str(r#"<details class="sub"><summary>Technical counts</summary><div class="stats">"#);
    for (k, n) in &by_kind { let _ = write!(out, " <b>{n}</b> {}", esc(k)); }
    if let Some(edges) = data.facts.get("edges").and_then(Value::as_object) {
        for (k, v) in edges { if let Some(n) = as_u64(v) { let _ = write!(out, " <b>{n}</b> {} edge", esc(k)); } }
    }
    out.push_str("</div></details>");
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
    use super::*;
    use serde_json::json;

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
        let seats = |row: serde_json::Value| { let mut d = ok(); d.facts.insert("records".into(), json!([row])); super::draw("seats", &d, None, json!({"seat": "seat-x"}).as_object().unwrap()) };
        let html = seats(json!({"seat": "seat-x", "state": "Listening", "worktree": long, "reason": format!("held {long}")}));
        assert_eq!(html.matches("srv/<wbr>node-a").count(), 2, "a break in the Where cell and in Why: {html}");
        assert!(html.contains("<wbr>."), "{html}");
        assert!(!html.contains("se<wbr>"), "a plain word is not split: {html}");
        let plain = seats(json!({"seat": "seat-x", "state": "Listening", "worktree": "/srv/p", "reason": "resting"}));
        assert!(plain.contains("resting") && plain.contains("/srv/p"), "{plain}");
    }

    /// An agent he just started reads Starting with no press; a sign or a crash is shown.
    #[test]
    fn an_agent_he_just_started_reads_starting_and_a_rest_reads_in_plain_words() {
        let page = |state: &str, reason: &str, started: bool| {
            let mut d = PageData::ready(vec![crate::backing::SourceReport::ready("seat records", std::path::Path::new("/state/seats"), true, 0)], Map::new());
            d.facts.insert("records".into(), json!([{"seat": "seat-a", "state": state, "reason": reason}]));
            let hand = super::Hand { door: Some("/owner/"), can_dm: true, can_picture: false, signed_in: true, missing: None };
            let reads = super::SeatsReads { tasks: &|| Ok(Vec::new()), open_rows: &|| None, lane: &|_| json!({"lines": []}), places: &Ok(Map::new()), starting: &|_| started };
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
        assert!(rest.contains(&format!("at rest since {}, by you, until {}", time("2026-12-23T13:56:00Z"), time("2026-12-23T15:00:00Z"))), "{rest}");
        assert!(!rest.contains("RESTING") && !rest.contains("recorded by"), "{rest}");
    }

    /// The seat card carries the seat's land share: the row's `lands` text is drawn on its line, and a row with no
    /// `lands` field (no ticket decided in the window) draws none.
    #[test]
    fn a_seat_card_shows_its_land_share() {
        let ok = || PageData::ready(vec![crate::backing::SourceReport::ready("seat records", std::path::Path::new("/state/seats"), true, 0)], Map::new());
        let seats = |row: serde_json::Value| { let mut d = ok(); d.facts.insert("records".into(), json!([row])); super::draw("seats", &d, None, json!({"seat": "seat-a"}).as_object().unwrap()) };
        let policy = crate::land_share::Policy::SHIPPED;
        let share = crate::land_share::LandShare { landed: 3, not_landed: 5, resubmitted: 1 };
        let field = crate::land_share::card_field(Some(&share), &policy);
        let html = seats(json!({"seat": "seat-a", "state": "Working", "lands": field}));
        assert!(html.contains("lands 12h: 3 of 8 (38%)"), "{html}");
        let none = seats(json!({"seat": "seat-a", "state": "Working"}));
        assert!(!none.contains("lands 12h"), "{none}");
    }

    /// An estate of invented agents with every kind of row the table has.
    fn estate() -> PageData {
        let now = now_unix_s();
        let row = |seat: &str, state: &str, age: u64, level: Option<u64>, mood_age: u64, dots: Value| json!({
            "seat": seat, "face": "(o_o)", "state": state, "last_turn_age": age, "running": level.unwrap_or(0) * 4, "cap": 13, "project": seat.split('-').next(),
            "family": "claude", "program": "claude-native", "window": "orca",
            "mood": {"level": level, "face": (["😡", "😡", "🙁", "😐", "🙂", "😄"][level.unwrap_or(0) as usize]), "mood": "calm", "age_s": mood_age, "at": now - mood_age as f64},
            "dots": {}, "traits": dots,
        });
        let dot = |d: &str, rd: &str| json!({"color": if d == "bad" { "red" } else { "yellow" }, "detail": rd});
        let mut records = vec![
            row("garden-planner", "Working", 3, Some(4), 600, json!({"harness": dot("bad", "behind 4 releases")})),
            row("garden-water", "Working", 40, Some(1), 61_000, json!({"cred_home": dot("bad", fleetd_seats::health::NEEDS_SIGNIN)})),
            row("kitchen-timer", "Listening", 900, Some(5), 7_300, json!({})),
            row("kitchen-scale", "Listening", 9_000, Some(3), 20_000, json!({"mcps": dot("warn", "one missing"), "skills": dot("bad", "3 missing"), "face": dot("warn", "none"), "harness": dot("bad", "old")})),
            row("library-index", "Crashed", 7_000, Some(2), 9_000, json!({})),
            row("library-loans", "Asleep", 90_000, None, 0, json!({"harness": dot("bad", "old")})),
            row("library-old", "Archived", 900_000, None, 0, json!({})),
            row("travel-maps", "Unknown", 9_000, None, 0, json!({})),
        ];
        for r in &mut records { for (key, _) in ELEVEN_DOTS { if r["traits"][*key].is_null() { r["traits"][*key] = json!({"color": "green", "detail": "ok"}); } } }
        PageData { state: "ok".into(), sources: Vec::new(), facts: json!({"records": records}).as_object().unwrap().clone() }
    }

    fn table(data: &PageData, ask: &str) -> (String, Vec<String>) {
        let query: Map<String, Value> = ask.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_owned(), json!(v))).collect();
        let html = draw("seats", data, None, &query);
        let seats = html.split(r#"<details data-seat=""#).skip(1).map(|s| s.split('"').next().unwrap().to_owned()).collect();
        (html, seats)
    }

    #[test]
    fn every_press_counts_the_rows_it_lists() {
        let data = estate();
        for (show, label) in SHOWS {
            for more in ["", "&project=library", "&q=kitchen", "&state=Listening"] {
                let (html, seats) = table(&data, &format!("show={show}{more}"));
                assert!(html.contains(&format!("{label} <b>{}</b>", seats.len())), "{show}{more}: {seats:?}");
            }
        }
        assert_eq!(table(&data, "").1, ["garden-water", "garden-planner", "kitchen-timer"]);
        assert_eq!(table(&data, "show=help").1, ["garden-water", "library-index"]);
        assert_eq!(table(&data, "show=all").1.len(), 7);
    }

    #[test]
    fn a_fault_reads_the_same_in_the_row_and_on_the_agents_own_page() {
        let data = estate();
        let row = |seat: &str| { let (html, _) = table(&data, &format!("show=all&q={seat}")); html.split("<summary>").nth(1).unwrap().split("</summary>").next().unwrap().to_owned() };
        for (seat, tone, words) in [("garden-planner", "warn", "program is an older version"), ("garden-water", "bad", "needs to sign in"), ("library-index", "bad", "its program crashed")] {
            let own = draw("seats", &data, None, json!({"seat": seat}).as_object().unwrap());
            assert!(row(seat).contains(&format!(r#"<span class="{tone}">{words}</span>"#)), "{}", row(seat));
            assert!(own.contains(&format!(r#"<b class="{tone}">{words}.</b>"#)), "{seat}: {own}");
        }
        assert!(row("kitchen-timer").contains(r#"<span class="wr"></span>"#) && !row("library-loans").contains("older"), "{}", row("kitchen-timer"));
        assert!(row("kitchen-scale").contains(">+2<") && !row("kitchen-scale").contains(r#"class="bad""#));
    }

    #[test]
    fn a_standing_choice_is_told_in_the_opened_part_and_counted_nowhere() {
        let mut data = estate();
        data.facts["records"][2]["traits"]["name"] = json!({"color": "yellow", "standing": true, "detail": "off the pattern"});
        let (html, _) = table(&data, "show=active&q=kitchen-timer");
        let row = html.split("<summary>").nth(1).unwrap().split_once("</summary>").unwrap().0;
        let opened = draw("seats", &data, None, json!({"seat": "kitchen-timer"}).as_object().unwrap());
        assert!(row.contains(r#"<span class="wr"></span>"#) && opened.contains("Set so by choice, name"), "{html}");
        assert!(html.contains("Needs help <b>0</b>"));
    }

    #[test]
    fn a_test_seat_owes_no_face_and_a_real_seat_keeps_it() {
        let mk = |test: Option<Value>| json!({
            "seat": "garden-water", "face": "", "state": "Working", "last_turn_age": 3, "running": 4, "cap": 13, "project": "garden",
            "family": "claude", "program": "claude-native", "window": "orca",
            "test": test,
            "dots": {}, "traits": {
                "face": {"color": "yellow", "detail": "none"},
                "harness": {"color": "red", "detail": "behind 4 releases"},
                "hooks": {"color": "green", "detail": "ok"}, "rules": {"color": "green", "detail": "ok"},
                "skills": {"color": "green", "detail": "ok"}, "mcps": {"color": "green", "detail": "ok"},
                "carry": {"color": "green", "detail": "ok"}, "project": {"color": "green", "detail": "ok"},
                "name": {"color": "green", "detail": "ok"}, "cred_home": {"color": "green", "detail": "ok"},
                "waiter": {"color": "green", "detail": "ok"},
            },
        });
        let faults_of_row = |row: &Value| {
            let data = PageData { state: "ok".into(), sources: Vec::new(), facts: json!({"records": [row.clone()]}).as_object().unwrap().clone() };
            let r = parse_agent_row(&data, row, now_unix_s(), &fleetd_infra::time::Zone::local());
            r.faults.iter().map(|f| (f.key, f.tone)).collect::<Vec<_>>()
        };
        // A test seat: the face sign is skipped, the real fault (harness behind) stays.
        let test = faults_of_row(&mk(Some(json!({"for": "a test", "until": now_unix_s() + 3600.0}))));
        assert!(!test.iter().any(|(k, _)| *k == "face"), "a test seat owes no face sign: {test:?}");
        assert!(test.iter().any(|(k, _)| *k == "harness"), "a real fault stays on a test seat: {test:?}");
        // A seat with no test mark: both the face sign and the real fault stay.
        let plain = faults_of_row(&mk(None));
        assert!(plain.iter().any(|(k, _)| *k == "face"), "a seat with no test mark keeps its face sign: {plain:?}");
        assert!(plain.iter().any(|(k, _)| *k == "harness"), "a real fault stays: {plain:?}");
    }

    #[test]
    fn what_a_program_does_not_have_is_no_sign_and_a_stopped_watch_is_said() {
        let mut data = estate();
        data.facts["records"][2]["traits"]["hooks"] = json!({"color": "yellow", "standing": true, "absent": true, "detail": "hookless harness"});
        data.facts["records"][2]["traits"]["carry"] = json!({"color": "green", "standing": true, "absent": true, "detail": "does not apply"});
        let (html, _) = table(&data, "show=active&q=kitchen-timer");
        let row = html.split("<summary>").nth(1).unwrap().split_once("</summary>").unwrap().0;
        let opened = draw("seats", &data, None, json!({"seat": "kitchen-timer"}).as_object().unwrap());
        assert!(row.contains(r#"<span class="wr"></span>"#) && opened.contains("Not in this program: hooks, Memory carry."), "{opened}");
        assert!(!opened.contains("Set so by choice") && !html.contains("Not watched since"), "{opened}");
        data.facts.insert("not_watched_since".into(), json!(now_unix_s() - 3600.0));
        assert!(table(&data, "").0.contains("Not watched since <time"));
    }

    #[test]
    fn a_column_sorts_every_row_and_turns_round_with_what_is_not_read_last() {
        let data = estate();
        let unhappy = ["garden-water", "library-index", "kitchen-scale", "garden-planner", "kitchen-timer"];
        assert_eq!(table(&data, "show=all&sort=mood").1[..5], unhappy);
        let turned = table(&data, "show=all&sort=mood&turn=1").1;
        assert_eq!(turned[..5].iter().rev().map(String::as_str).collect::<Vec<_>>(), unhappy);
        assert_eq!(table(&data, "show=all&sort=mood").1[5..], turned[5..]);
        let html = table(&data, "show=all&sort=mood").0;
        assert!(html.contains(r#"<span aria-sort="ascending"><a href="?show=all&amp;sort=mood&amp;turn=1""#), "{html}");
    }

    #[test]
    fn the_old_addresses_lead_to_the_list_that_holds_what_they_showed() {
        let data = estate();
        let all = table(&data, "show=all").1;
        assert_eq!(table(&data, "tab=now").1, table(&data, "").1);
        for old in ["tab=all", "tab=setup", "group=state", "tab=all&page=0"] { assert_eq!(table(&data, old).1.len(), all.len(), "{old}"); }
        assert_eq!(table(&data, "state=Asleep").1, ["library-loans"]);
        assert!(table(&data, "all=1").1 == ["library-old"]);
        let gone: Vec<Value> = ["Gone", "Retired", "Archived"].iter().map(|s| json!({"seat": format!("was-{s}"), "state": s})).collect();
        let left = PageData { facts: json!({"records": gone}).as_object().unwrap().clone(), ..estate() };
        for state in ["Gone", "Retired", "Archived"] { assert_eq!(table(&left, &format!("state={state}")).1, [format!("was-{state}")]); }
    }

    /// The seat sensor's own words for an agent that does not come back (fleetd_seats::health) put it under Needs help.
    #[test]
    fn an_agent_asked_and_unanswered_counts_under_needs_help() {
        let record = json!({"seat": "travel-late", "state": "Listening", "dots": {"health": {"dot": "bad", "reading": "asked and unanswered 40m"}}});
        let data = PageData { facts: json!({"records": [record]}).as_object().unwrap().clone(), ..estate() };
        let (html, rows) = table(&data, "show=help");
        assert!(rows == ["travel-late"] && html.contains("Needs help <b>1</b>"), "{html}");
    }
}
