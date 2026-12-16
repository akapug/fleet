//! HTML renderers for `/roster`, `/team`, `/seats`, `/trace`, plus the shared `"read X ago"` `<h1>` helper.
//! Renders strictly from `PageData` with full HTML escaping, explicit `UNKNOWN` when backing
//! sources or fields are absent, zero direct filesystem reads, and zero door links on `/roster` and `/team`.

use crate::backing::PageData;
use crate::decisions::free_text;
use crate::pages_b2::{qenc, row_window};
use crate::render::{ago_words, esc};
use crate::roster::epoch_secs;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const STALE_TURN_S: u64 = 3600;
const NO_PROJECT: &str = "no project read";
const DEFAULT_SINCE: &str = "1h";
const TRACE_WINDOWS: &[&str] = &["15m", "1h", "6h", "24h"];
const TRACE_CATEGORIES: &[&str] = &["request", "tool", "turn", "chat", "hook", "queue", "bones", "edge", "context"];
const TRACE_PAGE_SIZE: usize = 50;
const SEATS_PAGE_SIZE: usize = 20;
const TEAM_PAGE_SIZE: usize = 50;

const CAPABILITIES: &[(&str, &str)] = &[
    ("beacon", "beacon liveness"), ("health", "seat health"), ("hooks", "hooks answering"),
    ("hookpaths", "hook programs"), ("rules", "rules injected"), ("skills", "skills"),
    ("mcps", "MCPs"), ("lanes", "lanes"), ("mood", "mood"),
];

const SEAT_TONES: &[(&str, &str)] = &[
    ("Working", "ok"), ("Listening", "ok"), ("Paused", ""), ("Unattended", "warn"), ("Asleep", ""),
    ("Unknown", "warn"), ("Gone", "warn"), ("Cut off", "bad"), ("Crashed", "bad"), ("Archived", ""), ("Retired", ""), ("Parked", ""),
];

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
    let title = match page_key { "roster" => "Agent roster", "team" => "Team", "seats" => "Seats", "trace" => "Trace", _ => page_key };
    let age_s = page_age_s(data);
    let mut out = format!(r#"<section class="panel" data-view="{}">"#, esc(page_key));
    if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
        let _ = write!(out, r#"<h1>{} <small>read {} ago</small> <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}</p></section>"#, esc(title), ago_words(age_s), esc(why));
        return out;
    }
    match page_key {
        "roster" => draw_roster(data, query, age_s, &mut out),
        "team" => draw_team(data, query, age_s, &mut out),
        "seats" => draw_seats(data, door, query, age_s, &mut out),
        "trace" => draw_trace(data, query, age_s, &mut out),
        _ => {}
    }
    out.push_str("</section>");
    out
}

// -- /roster --------------------------------------------------------------------------------

struct RosterRow {
    seat: String, face: String, role: String, state: String, reason: String, provider: String,
    family: String, harness: String, model: String, project: String, baseload: bool, cred_home: String,
    dots: Vec<(&'static str, &'static str, String, Option<u64>)>,
    last_str: String, last_age: Option<u64>, last_stale: bool, last_why: String,
    fold: String, fold_dot: &'static str, fold_text: String, fold_age: Option<u64>,
    can: String, can_text: String, can_end: Option<i64>,
    code_cls: &'static str, code_word: String, code_why: String,
    kids: Option<u64>, kids_why: String,
}

pub(crate) fn norm_dot(s: &str) -> &'static str {
    match s { "ok" => "ok", "warn" => "warn", "bad" => "bad", _ => "unknown" }
}

pub(crate) fn verdict_dot(v: &str) -> &'static str {
    match v.trim().to_ascii_lowercase().as_str() {
        "covered" | "trusted" | "ok" | "healthy" | "folded" | "under" | "done" | "n/a" => "ok",
        "partial" | "waking" | "busy" | "cooling" | "waiting" | "full" | "resting" => "warn",
        "deaf" | "deaf_in_effect" | "deaf-in-effect" | "disagree" | "over" | "refused" | "firing" | "walled" => "bad",
        _ => "unknown",
    }
}

fn dot_glyph(d: &str) -> &'static str { match d { "ok" => "●", "warn" => "◐", "bad" => "○", _ => "·" } }
fn dot_order(d: &str) -> u8 { match d { "bad" => 0, "warn" => 1, "ok" => 3, _ => 2 } }
fn owes_no_reading(st: &str) -> bool {
    st_in(st, &["asleep", "saved only", "crashed", "gone", "retired", "archived", "parked", "paused", "unattended"])
}

fn extract_dot(r: &Value, key: &str, label: &'static str) -> (&'static str, &'static str, String, Option<u64>) {
    let raw = r.get("dots").and_then(|d| {
        d.get(key).or_else(|| d.as_array().and_then(|a| a.iter().find(|e| e.get("key").and_then(Value::as_str) == Some(key))))
    }).or_else(|| r.get("capabilities").and_then(|c| c.get(key)));
    match raw {
        Some(Value::String(s)) => (label, verdict_dot(s), s.clone(), None),
        Some(Value::Object(o)) => {
            let v = o.get("verdict").and_then(Value::as_str).unwrap_or("");
            let d = o.get("dot").and_then(Value::as_str).map(norm_dot).unwrap_or_else(|| verdict_dot(v));
            let rd = opt_str(o, "reading").unwrap_or(if v.is_empty() { "not read" } else { v });
            (label, d, rd.to_owned(), o.get("age_s").and_then(as_u64))
        }
        _ => (label, "unknown", "not read".into(), None),
    }
}

fn parse_roster_row(data: &PageData, r: &Value, now_s: f64) -> RosterRow {
    let (seat, state) = (pick(r, &["seat"]), pick(r, &["state", "status"]));
    let down = owes_no_reading(&state);
    let dots = CAPABILITIES.iter().map(|&(k, lab)| extract_dot(r, k, lab)).collect();
    let last_age = r.get("last_turn_age").and_then(as_u64)
        .or_else(|| r.get("updated").and_then(epoch_secs).map(|t| age_since(now_s, t)));
    let (last_raw, last_why) = (pick(r, &["last_turn"]), pick(r, &["last_turn_why"]));
    let last_str = if let Some(a) = last_age { ago_words(a) }
        else if !last_raw.is_empty() { last_raw.clone() }
        else if down && last_why.is_empty() { state.to_ascii_lowercase() }
        else { "never".into() };
    let last_stale = r.get("last_turn_stale").and_then(Value::as_bool)
        .unwrap_or_else(|| last_age.map_or(last_raw.is_empty() && !down, |a| a > STALE_TURN_S));
    let (fold, fold_dot, fold_text, fold_age) = match r.get("autofold") {
        Some(Value::Object(o)) => {
            let age = o.get("age_s").and_then(as_u64);
            if let Some(rf) = opt_str(o, "refused") {
                ("refused".into(), "bad", clip(rf, 180), age)
            } else {
                let dec = o.get("decision").and_then(Value::as_str).unwrap_or("unknown");
                let dot = o.get("dot").and_then(Value::as_str).map(norm_dot).unwrap_or_else(|| verdict_dot(dec));
                let txt = o.get("text").or_else(|| o.get("why")).and_then(Value::as_str).unwrap_or(dec);
                (dec.to_owned(), dot, clip(txt, 180), age)
            }
        }
        Some(Value::String(s)) if !s.is_empty() => (
            s.clone(),
            r.get("autofold_dot").and_then(Value::as_str).map(norm_dot).unwrap_or_else(|| verdict_dot(s)),
            pick(r, &["autofold_text"]),
            r.get("autofold_age").and_then(as_u64),
        ),
        _ => ("unknown".into(), "unknown", "the sweep filed no decision word".into(), None),
    };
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
        _ => ("", "unread".into()),
    };
    let cred_home = pick(r, &["cred_home", "config_home"]).trim_end_matches('/').rsplit('/').next().unwrap_or("").to_owned();
    RosterRow {
        face: seat_face(data, r, &seat), seat, role: pick(r, &["role"]), state, reason: pick(r, &["reason", "why"]),
        provider: pick(r, &["provider"]), family: pick(r, &["family"]), harness: pick(r, &["harness"]),
        model: pick(r, &["model", "upstream_model"]), project: pick(r, &["project"]),
        baseload: r.get("baseload").and_then(Value::as_bool).unwrap_or(false), cred_home, dots,
        last_str, last_age, last_stale, last_why, fold, fold_dot, fold_text, fold_age, can, can_text, can_end,
        code_cls, code_word, code_why,
        kids: r.get("children").or_else(|| r.get("live_children")).and_then(as_u64),
        kids_why: pick(r, &["children_why"]),
    }
}

fn draw_roster(data: &PageData, query: &Map<String, Value>, age_s: u64, out: &mut String) {
    let now_s = now_unix_s();
    let all_rows: Vec<RosterRow> = rows_of(data, "records").iter().map(|r| parse_roster_row(data, r, now_s)).collect();
    let (one, show_all) = (qstr(query, "seat"), qstr(query, "all") == "1");
    let mut shown: Vec<&RosterRow> = all_rows.iter().filter(|r| {
        if !one.is_empty() { r.seat == one } else { show_all || !r.state.eq_ignore_ascii_case("retired") }
    }).collect();
    let worst = |r: &RosterRow| r.dots.iter().map(|d| dot_order(d.1)).chain(std::iter::once(dot_order(r.fold_dot))).min().unwrap_or(3);
    shown.sort_by(|a, b| worst(a).cmp(&worst(b)).then_with(|| a.seat.cmp(&b.seat)));

    let (mut full, mut partial, mut unknown) = (0usize, 0usize, 0usize);
    for r in &shown {
        let can_dot = match r.can.as_str() { "walled" | "refused" => Some("bad"), "resting" => Some("warn"), "unknown" => Some("unknown"), _ => None };
        let extra = [Some(r.fold_dot), r.last_stale.then_some("warn"), can_dot];
        let (mut has_unk, mut all_ok) = (false, true);
        for d in r.dots.iter().map(|d| d.1).chain(extra.into_iter().flatten()) {
            if d == "unknown" { has_unk = true; break; }
            if d != "ok" { all_ok = false; }
        }
        if has_unk { unknown += 1; } else if all_ok { full += 1; } else { partial += 1; }
    }

    out.push_str(&h1_with_age("Agent roster", "one row per seat: harness, model, project, cred home, and a dot per capability that makes it a first-class citizen", age_s));
    let _ = write!(out, r#"<p class="stats"><b>{} seats</b> &middot; <b class="ok">{full} fully green</b> &middot; <b class="warn">{partial} partial</b> &middot; <b>{unknown} UNKNOWN</b></p>"#, shown.len());
    out.push_str(r#"<p class="tkey"><i class="ok">●</i> <i class="warn">◐</i> <i class="bad">○</i> <i class="unknown">·</i> <small>green: the sensor read and said all is well. amber: a partial or transient state. red: it read and said broken. grey: it could not be read (hover a dot for the sensor, its reading and its age; a stale green is still green).</small></p>"#);

    if shown.is_empty() {
        out.push_str(r#"<p class="sub">No seats in roster.</p>"#);
    } else {
        out.push_str(r#"<div class="scroll"><table class="cols"><tr><th class="seat">Seat, harness, model, project</th>"#);
        for &(_, lab) in CAPABILITIES { let _ = write!(out, "<th>{}</th>", esc(lab)); }
        out.push_str("<th>Last turn</th><th>Autofold</th><th>Can work now</th><th>Code mode</th><th>Live children</th></tr>");
        for r in &shown {
            let down = owes_no_reading(&r.state);
            let said = format!("{}: {}", r.state, clip(&r.reason, 180));
            let sub1 = join_ne(&[&r.role, &r.state, if !r.provider.is_empty() { &r.provider } else { &r.family }]);
            let sub2 = join_ne(&[&r.harness, &r.model, &r.project, if r.baseload { "baseload" } else { &r.provider }, &r.cred_home]);
            let _ = write!(out, r#"<tr><td class="seat" title="{}">{}<b>{}</b><p class="sub">{}</p><p class="sub">{}</p></td>"#, esc(&r.seat), face_span(&r.face), esc(&r.seat), esc(&sub1), esc(&sub2));
            for &(lab, dot, ref rd, age) in &r.dots {
                let title = format!("{lab}: {rd}{}", age.map_or_else(String::new, |a| format!(" ({})", ago_words(a))));
                let _ = write!(out, r#"<td class="dot {dot}" title="{}"><span aria-label="{}">{}</span></td>"#, esc(&title), esc(lab), dot_glyph(dot));
            }
            let last_cls = if r.last_stale && !down { "warn" } else { "" };
            let last_tip = if !r.last_why.is_empty() { &r.last_why } else if down && r.last_age.is_none() { &said } else { "the newest beat marker or roster stamp" };
            let stale_tag = if r.last_stale && r.last_age.is_some() { " (stale)" } else { "" };
            let fold_age = r.fold_age.map_or_else(String::new, |a| format!(" ({})", ago_words(a)));
            let can_cls = match r.can.as_str() { "ok" => "", "walled" | "refused" => "bad", "unknown" => "unknown", _ => "warn" };
            let can_end = r.can_end.map_or_else(String::new, |t| format!(" &middot; {}", esc(&utc_clock(t))));
            let can_sub = if !r.can_text.is_empty() && r.can != "ok" { format!(" <small>{}</small>", esc(&r.can_text)) } else { String::new() };
            let code_tip = if !r.code_why.is_empty() { &r.code_why } else if down { &said } else { "" };
            let (kid_cls, kid_txt) = r.kids.map_or(("warn", "not read".into()), |n| ("", format!("{n} live")));
            let kid_tip = if r.kids_why.is_empty() { "live subagents in the proved live session" } else { &r.kids_why };
            let _ = write!(
                out,
                r#"<td class="{last_cls}" title="{}">{}{stale_tag}</td><td class="{}" title="{}">{}{fold_age}</td><td class="{can_cls}">{}{can_end}{can_sub}</td><td class="{}" title="{}">{}</td><td class="{kid_cls}" title="{}">{kid_txt}</td></tr>"#,
                esc(last_tip), esc(&r.last_str), r.fold_dot, esc(&r.fold_text), esc(&r.fold),
                esc(&r.can), r.code_cls, esc(code_tip), esc(&r.code_word), esc(kid_tip),
            );
        }
        out.push_str("</table></div>");
    }
    if !show_all && one.is_empty() && shown.len() < all_rows.len() {
        let _ = write!(out, r#"<p class="sub">showing {} of {} seats, worst first; <a href="?all=1">every seat including retired</a>.</p>"#, shown.len(), all_rows.len());
    }
    let _ = write!(
        out,
        r#"<p class="notice">Grey is a sensor this page could not read, never a guessed green: hover any dot for its sensor, its reading and its age. A last turn older than {} reads stale. <b>Autofold</b> is the sweep's last decision, and a refusal stands red with its reason until it clears. <b>Code mode</b> red means a resume pinned the ordinary tools. A seat with no live child is not red: spare capacity is not a fault. <b>MCPs</b> counts declared servers, never loaded ones. {}</p>"#,
        ago_words(STALE_TURN_S),
        same_cli(&["fleet seat list --json; fleet beacons --json; fleet q seat-health; fleet seat fold status SEAT"]),
    );
}

// -- /team ----------------------------------------------------------------------------------

struct TeamAgent { label: String, kind: String, age_s: u64, workflow: String }
struct TeamSeat<'a> {
    raw: &'a Value, seat: String, state: String, role: String, family: String, project: String, face: String,
    running: Option<u64>, cap: Option<u64>, agents_why: Option<String>,
    ordinary: Vec<TeamAgent>, swarms: BTreeMap<String, Vec<TeamAgent>>, live_fallback: Option<String>,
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

fn process_li(node: &Value, out: &mut String, depth: usize) {
    if depth > 16 { return; }
    let (cli, pid, sess) = (pick(node, &["cli"]), pick(node, &["pid"]), pick(node, &["session"]));
    let hl = if node.get("headless").and_then(Value::as_bool).unwrap_or(false) { " (headless helper)" } else { "" };
    out.push_str(&format!(
        "<li>{} pid {} <small>{}{hl}</small>",
        esc(if cli.is_empty() { "agent" } else { &cli }), esc(&pid), esc(if sess.is_empty() { "session UNKNOWN" } else { &sess }),
    ));
    if let Some(kids) = node.get("children").and_then(Value::as_array).filter(|k| !k.is_empty()) {
        out.push_str("<ul>");
        for k in kids { process_li(k, out, depth + 1); }
        out.push_str("</ul>");
    }
    out.push_str("</li>");
}

fn draw_team(data: &PageData, query: &Map<String, Value>, age_s: u64, out: &mut String) {
    let show_all = qstr(query, "all") == "1";
    let mut left_out = 0usize;
    let mut seats = Vec::new();
    for r in rows_of(data, "records") {
        let state = pick(r, &["state", "status"]);
        if state.eq_ignore_ascii_case("retired") { continue; }
        if !show_all && is_left_out(&state) { left_out += 1; continue; }
        let seat = pick(r, &["seat"]);
        let proj = pick(r, &["project"]);
        let mut agents_why = { let w = pick(r, &["agents_why"]); (!w.is_empty()).then_some(w) };
        let (mut ordinary, mut swarms): (Vec<TeamAgent>, BTreeMap<String, Vec<TeamAgent>>) = (Vec::new(), BTreeMap::new());
        let (has_a, has_s) = (r.get("agents").and_then(Value::as_array).is_some(), r.get("swarms").and_then(Value::as_array).is_some());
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
        let live_fallback = if agents_why.is_none() && !has_a && !has_s {
            let sc = pick(r, &["live_agents", "live_children"]);
            if sc.is_empty() { agents_why = Some("UNKNOWN: live child census not read".into()); None } else { Some(sc) }
        } else { None };
        seats.push(TeamSeat {
            raw: r, face: seat_face(data, r, &seat), seat, state, role: pick(r, &["role"]), family: pick(r, &["family"]),
            project: if proj.is_empty() { NO_PROJECT.into() } else { proj },
            running: r.get("running").and_then(as_u64), cap: r.get("cap").and_then(as_u64),
            agents_why, ordinary, swarms, live_fallback,
        });
    }
    let up = seats.iter().filter(|s| is_seat_up(&s.state)).count();
    let ord_n: usize = seats.iter().map(|s| s.ordinary.len()).sum();
    let sw_n: usize = seats.iter().map(|s| s.swarms.len()).sum();
    let sw_ag_n: usize = seats.iter().flat_map(|s| s.swarms.values()).map(Vec::len).sum();
    let unread = seats.iter().filter(|s| s.agents_why.is_some()).count();

    let mut groups: BTreeMap<String, Vec<&TeamSeat<'_>>> = BTreeMap::new();
    for s in &seats { groups.entry(s.project.clone()).or_default().push(s); }
    let mut order: Vec<String> = groups.keys().cloned().collect();
    order.sort_by(|a, b| (a == NO_PROJECT).cmp(&(b == NO_PROJECT)).then_with(|| a.cmp(b)));

    let sub = if left_out > 0 {
        format!(r#"every project's live subagents and workflow swarms; {left_out} archived or gone left out (<a href="?all=1">show all</a>); each seat's dots are on the <a href="/roster">Agent roster</a>"#)
    } else {
        r#"every project's live subagents and workflow swarms; each seat's dots are on the <a href="/roster">Agent roster</a>"#.into()
    };
    out.push_str(&h1_with_age("Team", &sub, age_s));
    let sub_agents = format!(
        "{}{}",
        if unread == 0 { "live now".into() } else { format!("live floor; {unread} seats not read") },
        if sw_ag_n > 0 { format!(", {sw_ag_n} more in swarms") } else { String::new() },
    );
    out.push_str(&format!(
        r#"<div class="tiles">{}{}{}{}</div>"#,
        tile("/roster", "Seats", &seats.len().to_string(), &format!("{up} up; each seat's dots, last turn and automatic fold are on the Agent roster"), ""),
        tile("/capacity", "Subagents", &ord_n.to_string(), &sub_agents, if unread > 0 { "warn" } else { "" }),
        tile("/team", "Swarms", &sw_n.to_string(), if unread == 0 { "workflow runs live" } else { "known workflow runs; incomplete census" }, ""),
        tile("/projects", "Projects", &order.len().to_string(), "with a seat", ""),
    ));
    if let Some(why) = opt_str(&data.facts, "memos_why") {
        let _ = write!(out, r#"<p class="notice warn">Running and cap did not read: {}.</p>"#, esc(why));
    }
    let filter = qstr(query, "project");
    let _ = write!(out, r#"<div class="chips">{}"#, chip(filter.is_empty(), "?", "all"));
    for p in &order {
        let n = groups.get(p).map_or(0, Vec::len);
        let _ = write!(out, "{}", chip(filter == *p, &format!("?project={}", qenc(p)), &format!("{p} {n}")));
    }
    out.push_str("</div>");
    if order.is_empty() { out.push_str(r#"<p class="sub">No team seats active.</p>"#); }

    let fmt_agent = |a: &TeamAgent| format!("<b>{}</b> <small>{}, {} ago</small>", esc(&a.label), esc(&a.kind), ago_words(a.age_s));
    let mut flat: Vec<(&str, &TeamSeat<'_>)> = Vec::new();
    for proj in &order {
        if !filter.is_empty() && filter != *proj { continue; }
        let mut gs = groups.get(proj).cloned().unwrap_or_default();
        gs.sort_by(|a, b| {
            let act = |s: &TeamSeat<'_>| !(s.ordinary.is_empty() && s.swarms.is_empty()) || is_seat_up(&s.state);
            (!act(a)).cmp(&(!act(b))).then_with(|| a.seat.cmp(&b.seat))
        });
        for s in gs { flat.push((proj.as_str(), s)); }
    }
    let (page_rows, nav) = row_window(&flat, query, "page", "/team", TEAM_PAGE_SIZE);
    out.push_str(&nav);
    let mut idx = 0usize;
    while idx < page_rows.len() {
        let proj = page_rows[idx].0;
        let start = idx;
        while idx < page_rows.len() && page_rows[idx].0 == proj { idx += 1; }
        let gs = &page_rows[start..idx];
        let kids_n: usize = gs.iter().map(|(_, s)| s.ordinary.len() + s.swarms.values().map(Vec::len).sum::<usize>()).sum();
        let head = if proj == NO_PROJECT { esc(proj) } else { format!(r#"<a href="/projects?q={}">{}</a>"#, qenc(proj), esc(proj)) };
        let _ = write!(out, r#"<h2>{head} <small>{} seats, {kids_n} known live children</small></h2><div class="scroll"><table class="labelled cols"><tr><th>Seat</th><th>Live agents</th><th>Processes</th><th></th></tr>"#, gs.len());
        for (_, s) in gs {
            let run = match (s.running, s.cap) { (Some(r), Some(c)) => format!(" {r} of {c}"), (Some(r), None) => format!(" {r}"), _ => String::new() };
            let has_procs = match s.raw.get("processes") {
                Some(Value::Array(arr)) => !arr.is_empty(),
                Some(Value::String(txt)) => !txt.is_empty(),
                _ => false,
            };
            let detail = if let Some(w) = &s.agents_why {
                format!(r#"<span class="sub">agents not read: {}</span>"#, esc(w))
            } else if let Some(fb) = &s.live_fallback {
                esc(fb)
            } else {
                let mut bits: Vec<String> = s.ordinary.iter().map(fmt_agent).collect();
                for (sid, ags) in &s.swarms {
                    let lis: String = ags.iter().map(|a| format!("<li>{}</li>", fmt_agent(a))).collect();
                    bits.push(format!("<b>swarm {}</b> <small>{} agents</small><ul>{lis}</ul>", esc(sid), ags.len()));
                }
                if bits.is_empty() {
                    if !has_procs && owes_no_reading(&s.state) {
                        format!(r#"<span class="sub">{} (no live process)</span>"#, esc(&s.state.to_ascii_lowercase()))
                    } else {
                        r#"<span class="sub">no subagent running in the proved live session</span>"#.into()
                    }
                } else {
                    bits.join("<br>")
                }
            };
            let procs = match s.raw.get("processes") {
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    let mut lis = String::new();
                    for node in arr { process_li(node, &mut lis, 0); }
                    format!("<details><summary>process tree</summary><ul>{lis}</ul></details>")
                }
                Some(Value::String(txt)) if !txt.is_empty() => format!("<details><summary>process tree</summary><ul><li>{}</li></ul></details>", esc(txt)),
                _ => r#"<span class="sub">no proved process</span>"#.into(),
            };
            let _ = write!(
                out,
                r#"<tr><td class="seat" title="{}">{}<a href="/roster?seat={}">{}</a> {} <small>{}{}</small></td><td class="prose">{detail}</td><td class="prose">{procs}</td><td><a class="pill" href="/seats?state={}">its seat card</a></td></tr>"#,
                esc(&s.seat), face_span(&s.face), qenc(&s.seat), esc(&s.seat),
                pill(seat_tone(&s.state), if s.state.is_empty() { "?" } else { &s.state }),
                esc(&join_ne(&[&s.role, &s.family])), esc(&run), qenc(&s.state),
            );
        }
        out.push_str("</table></div>");
    }
    let _ = write!(
        out,
        r#"<p class="sub">Running and cap are the seat's free-slots memo (<a href="/capacity">Capacity</a>); children use the canonical spawn census of the proved live session. UNKNOWN is not zero.</p>{}"#,
        same_cli(&["fleet seat list --json", "fleet who --json", "fleet capacity board"]),
    );
}

// -- /seats ---------------------------------------------------------------------------------

fn trait_strip(r: &Value) -> String {
    let Some(traits) = r.get("traits").and_then(Value::as_object) else { return String::new() };
    let mut out = String::from(r#"<p class="traits">"#);
    for name in crate::seat_card::TRAITS {
        let b = traits.get(name);
        let color = b.and_then(|b| b.get("color")).and_then(Value::as_str).unwrap_or("");
        let label = name.replace('_', " ");
        if color == "green" {
            let _ = write!(out, r#"<i data-trait="{name}" data-color="green">{}</i>"#, esc(&label));
        } else {
            let detail = clip(b.and_then(|b| b.get("detail")).and_then(Value::as_str).unwrap_or("not read"), 80);
            let _ = write!(out, r#"<i data-trait="{name}" data-color="{}" title="{}">{}</i>"#, esc(color), esc(&detail), esc(&label));
        }
    }
    out.push_str("</p>");
    out
}

fn seat_tone(st: &str) -> &'static str {
    if st.eq_ignore_ascii_case("up") { return "ok"; }
    SEAT_TONES.iter().find_map(|&(k, t)| k.eq_ignore_ascii_case(st).then_some(t)).unwrap_or("warn")
}
fn seat_order(st: &str) -> usize { SEAT_TONES.iter().position(|&(k, _)| k.eq_ignore_ascii_case(st)).unwrap_or(SEAT_TONES.len()) }
fn is_seat_up(st: &str) -> bool { st_in(st, &["working", "listening", "up"]) }
fn is_down_intent(st: &str) -> bool { st_in(st, &["paused", "unattended", "asleep", "retired", "parked", "archived"]) }
fn is_trouble(st: &str) -> bool { st_in(st, &["unknown", "gone", "cut off", "crashed"]) }
fn is_proven_down(st: &str) -> bool { st_in(st, &["cut off", "crashed"]) }
fn is_left_out(st: &str) -> bool { st_in(st, &["archived", "gone", "retired"]) }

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
    format!(r#"<div class="node"><h3>Readiness {}</h3>{body}</div>"#, pill(vt, &verdict))
}

/// The Orca line of the board's version sensor (crate::seat_walk::versions, fleetd_seats::versionlag::judge_orca): one pill for
/// the worst part, then each GUI and daemon with the release it runs and what to do. Absent when no walk read the machine.
fn render_orca(data: &PageData) -> String {
    let Some(orca) = data.facts.get("orca").filter(|o| o.is_object()) else { return String::new() };
    let tone = |c: &str| match c { "green" => ("ok", "CURRENT"), "red" => ("bad", "BEHIND"), _ => ("warn", "CHECK") };
    let (cls, word) = tone(orca.get("color").and_then(Value::as_str).unwrap_or("yellow"));
    let mut body = format!(r#"<p class="sub">{}</p>"#, esc(&clip(orca.get("detail").and_then(Value::as_str).unwrap_or(""), 600)));
    for p in orca.get("parts").and_then(Value::as_array).into_iter().flatten() {
        let (pc, pw) = tone(p.get("color").and_then(Value::as_str).unwrap_or("yellow"));
        let _ = write!(body, r#"<p class="sub">{} {}</p>"#, pill(pc, pw), esc(&clip(p.get("detail").and_then(Value::as_str).unwrap_or(""), 600)));
    }
    format!(r#"<div class="node" data-sensor="orca-version"><h3>Orca version {}</h3>{body}</div>"#, pill(cls, word))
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
        r#"<p class="sub">No seat shown here records its tool calls in a notary log (notary.enabled is off on its proxy).</p>"#.into()
    };
    format!(r#"<div class="node"><h3>Notary</h3>{body}{}</div>"#, same_cli(&["fleet notary status SEAT", "fleet notary digest SEAT"]))
}

fn draw_seats(data: &PageData, door: Option<&str>, query: &Map<String, Value>, age_s: u64, out: &mut String) {
    let now_s = now_unix_s();
    let all: Vec<&Value> = rows_of(data, "records").iter().collect();
    let (mut counts, mut left_out) = (BTreeMap::<String, usize>::new(), 0usize);
    for r in &all {
        let st = pick(r, &["state", "status"]);
        let k = if st.is_empty() { "?".into() } else { st };
        if is_left_out(&k) { left_out += 1; }
        *counts.entry(k).or_insert(0) += 1;
    }
    let seated = all.len().saturating_sub(left_out);
    let (filter, show_all) = (qstr(query, "state"), qstr(query, "all") == "1");
    let mut shown: Vec<&Value> = all.iter().copied().filter(|r| {
        let st = pick(r, &["state", "status"]);
        if !filter.is_empty() { st.eq_ignore_ascii_case(&filter) } else { show_all || !is_left_out(&st) }
    }).collect();
    shown.sort_by(|a, b| {
        seat_order(&pick(a, &["state", "status"])).cmp(&seat_order(&pick(b, &["state", "status"])))
            .then_with(|| pick(a, &["seat"]).cmp(&pick(b, &["seat"])))
    });
    let which = if !filter.is_empty() { format!(r#"showing {} only, <a href="/seats">all but archived, gone and retired</a>"#, esc(&filter)) }
        else if show_all { r#"showing every seat, <a href="/seats">leave out archived, gone and retired</a>"#.into() }
        else { r#"archived, gone and retired seats are left out; their tiles list them, <a href="?all=1">every seat</a>"#.into() };
    out.push_str(&h1_with_age("Seats", &format!("{seated} seat{}, {left_out} archived, gone or retired listed in their tiles; {which}", if seated == 1 { "" } else { "s" }), age_s));
    out.push_str(&format!(r#"<div class="nodes">{}{}{}</div>"#, render_readiness(data, &all), render_orca(data), render_notary(data, &shown)));

    let mut tile_names: Vec<String> = SEAT_TONES.iter().filter(|&&(n, _)| counts.contains_key(n)).map(|&(n, _)| n.to_owned()).collect();
    for k in counts.keys() { if !tile_names.contains(k) { tile_names.push(k.clone()); } }
    out.push_str(r#"<div class="tiles">"#);
    for name in &tile_names {
        let n = counts.get(name).copied().unwrap_or(0);
        let cls = match seat_tone(name) { "bad" | "warn" => "warn", _ => "" };
        out.push_str(&tile(&format!("?state={}", qenc(name)), name, &n.to_string(), if n == 1 { "seat" } else { "seats" }, cls));
    }
    out.push_str("</div><h2>Each seat</h2>");
    if let Some(d) = door {
        out.push_str(&format!(r#"<p class="sub">Each seat's link opens <a href="{}">your door</a> on it: message it, give it kudos, rest it, end its rest, resume or relaunch it, or rename it. Rest and End rest stop and wake nothing; each needs your confirmation.</p>"#, esc(d)));
    } else {
        out.push_str(r#"<p class="notice warn">Your door is not running in this fleetd, so messaging a seat, kudos, rest, resume and rename are not offered here.</p>"#);
    }
    if shown.is_empty() {
        out.push_str(r#"<p class="sub">No seat in this state.</p>"#);
    } else {
        let (page_shown, nav) = row_window(&shown, query, "page", "/seats", SEATS_PAGE_SIZE);
        out.push_str(&nav);
        out.push_str(r#"<div class="scroll"><table class="cols"><tr><th>Seat</th><th>State</th><th>Mood</th><th>Why</th><th>Where</th><th>Age</th><th></th></tr>"#);
        for &r in page_shown {
            let (seat, state) = (pick(r, &["seat"]), pick(r, &["state", "status"]));
            let meta = join_ne(&[&pick(r, &["role"]), &pick(r, &["family"]), &pick(r, &["harness"])]);
            let seat_age = r.get("age_s").and_then(as_u64)
                .or_else(|| r.get("updated").and_then(epoch_secs).map(|t| age_since(now_s, t)))
                .map(|a| format!("{} ago", ago_words(a)))
                .unwrap_or_else(|| { let lt = pick(r, &["last_turn"]); if lt.is_empty() { "-".into() } else { lt } });
            let held = pick(r, &["reason", "why"]).starts_with("RESTING (");
            let act = door.filter(|_| !seat.is_empty()).map_or_else(String::new, |d| {
                let (mark, word) = if held { ("&#9745;", "held") } else { ("&#9744;", "hold") };
                format!(r#"<a class="pill" href="{}">{mark} {word}</a> <a class="pill" href="{}">open door</a>"#,
                        esc(&format!("{d}?seat={}&held={}", qenc(&seat), i32::from(held))), esc(&format!("{d}?seat={}", qenc(&seat))))
            });
            let tone = seat_tone(&state);
            let dot = dot_glyph(tone);
            let _ = write!(
                out,
                r#"<tr><td class="seat" title="{}">{}<b>{}</b><p class="sub">{}</p>{}</td><td><span class="pill {tone}"><span aria-hidden="true">{dot}</span> {}</span></td>{}<td class="prose">{}</td><td class="prose">{}</td><td>{}</td><td>{act}</td></tr>"#,
                esc(&seat), face_span(&seat_face(data, r, &seat)), free_text(if seat.is_empty() { "?" } else { &seat }), free_text(&meta), trait_strip(r),
                esc(if state.is_empty() { "?" } else { &state }), mood_cell(r),
                free_text(&clip(&pick(r, &["reason", "why"]), 160)), free_text(&pick(r, &["worktree", "project", "where"])), esc(&seat_age),
            );
        }
        out.push_str("</table></div>");
    }

    out.push_str(r#"<h2>Claims <small>who holds which lane or resource now</small></h2>"#);
    let unread = matches!(data.facts.get("claims"), Some(Value::Null)) || opt_str(&data.facts, "claims_why").is_some();
    let mut claims: Vec<(String, String, u64)> = Vec::new();
    for c in rows_of(data, "claims") {
        let res = pick(c, &["resource", "what"]);
        if !res.is_empty() { claims.push((res, pick(c, &["holder", "seat"]), c.get("left_s").and_then(as_u64).unwrap_or(0))); }
    }
    for r in &all {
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
        out.push_str(r#"<div class="scroll"><table class="cols"><tr><th>What</th><th>Held by</th><th>Left</th></tr>"#);
        for (res, holder, left_s) in &claims {
            let _ = write!(out, "<tr><td><code>{}</code></td><td>{}</td><td>{}</td></tr>", esc(res), esc(if holder.is_empty() { "?" } else { holder }), ago_words(*left_s));
        }
        out.push_str("</table></div>");
    }
    out.push_str(&same_cli(&["fleet seat list", "fleet seat list --json", "fleet ready", "fleet chat claims", "fleet dm SEAT"]));
}

// -- /trace ---------------------------------------------------------------------------------

pub(crate) struct TraceRow { ts_us: Option<i64>, at: String, at_raw: String, seat: String, track: String, cat: String, name: String, dur: String, detail: String, ord: usize }

fn ts_to_us(ts: UtcTimestamp) -> i64 {
    let (s, n) = ts.unix_parts();
    s.saturating_mul(1_000_000) + i64::from(n / 1_000)
}

fn parse_ts_us(v: &Value) -> Option<i64> {
    if let Some(us) = v.get("ts_us").and_then(Value::as_i64) { return Some(us); }
    ["at", "ts", "time"].into_iter().find_map(|k| {
        let val = v.get(k)?;
        if let Some(t) = val.as_str().and_then(|s| UtcTimestamp::parse_iso_utc(s.trim())) {
            return Some(ts_to_us(t));
        }
        epoch_secs(val).map(|secs| (secs * 1_000_000.0).round() as i64)
    })
}

fn parse_window_us(raw: &str, anchor_us: i64) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() { return None; }
    if let Some(t) = UtcTimestamp::parse_iso_utc(s) { return Some(ts_to_us(t)); }
    let mult: i64 = match s.as_bytes().last().copied()? { b's' => 1, b'm' => 60, b'h' => 3_600, b'd' => 86_400, _ => return None };
    let num: i64 = s[..s.len() - 1].parse().ok().filter(|&n| n >= 0)?;
    Some(anchor_us.saturating_sub(num.saturating_mul(mult).saturating_mul(1_000_000)))
}

fn trace_href(since: &str, until: &str, seat: &str, cat: &str, extra: Option<(&str, &str)>) -> String {
    let mut pairs: Vec<(&str, &str)> = [("since", since), ("until", until), ("seat", seat), ("cat", cat)]
        .into_iter().filter(|&(_, v)| !v.is_empty()).collect();
    if let Some((k, v)) = extra { if !v.is_empty() { pairs.push((k, v)); } }
    if pairs.is_empty() { "/trace".into() }
    else { format!("/trace?{}", pairs.into_iter().map(|(k, v)| format!("{}={}", qenc(k), qenc(v))).collect::<Vec<_>>().join("&")) }
}

/// One /trace table row. The Time cell is ISO: a source that carries a raw epoch (number or numeric string —
/// the receipt console-pass.json found floats rendered verbatim) is formatted from `ts_us` and keeps its raw
/// value in a `title`; an ISO string source renders itself with no title.
pub(crate) fn draw_trace_row_html(r: &TraceRow) -> String {
    let (time_text, time_title) = if !r.at_raw.is_empty() && UtcTimestamp::parse_iso_utc(&r.at_raw).is_none() {
        let text = r.ts_us
            .and_then(|u| UtcTimestamp::from_unix_parts(u.div_euclid(1_000_000), (u.rem_euclid(1_000_000) as u32) * 1_000))
            .map(|t| t.format_utc_seconds())
            .unwrap_or_default();
        (text, r.at_raw.clone())
    } else {
        (r.at.clone(), String::new())
    };
    let time_title = if time_title.is_empty() { String::new() } else { format!(r#" title="{}""#, esc(&time_title)) };
    format!(
        r#"<tr><td class="id" data-h="Time"{time_title}><code>{}</code></td><td class="seat" data-h="Seat" title="{}">{}</td><td data-h="Track">{}</td><td data-h="Kind"><span class="pill">{}</span></td><td data-h="Event">{}</td><td data-h="Duration">{}</td><td class="sub" data-h="Details">{}</td></tr>"#,
        esc(&time_text), esc(&r.seat), esc(&r.seat), esc(&r.track),
        esc(if r.cat.is_empty() { "-" } else { &r.cat }), esc(&r.name),
        esc(if r.dur.is_empty() { "-" } else { &r.dur }), esc(if r.detail.is_empty() { "-" } else { &r.detail }),
    )
}

fn draw_trace(data: &PageData, query: &Map<String, Value>, age_s: u64, out: &mut String) {
    let since_param = qopt(query, "since");
    let since = since_param.clone().unwrap_or_else(|| DEFAULT_SINCE.into());
    let (until, seat) = (qstr(query, "until"), qstr(query, "seat"));
    let cat = qopt(query, "cat").or_else(|| qopt(query, "kind")).unwrap_or_default();
    let now_us = UtcTimestamp::now().map(ts_to_us).unwrap_or(0);

    let mut all_rows: Vec<TraceRow> = rows_of(data, "rows").iter().enumerate().map(|(ord, v)| {
        let ts_us = parse_ts_us(v);
        let at_raw = pick(v, &["at", "ts", "time"]);
        let at = if at_raw.is_empty() {
            ts_us.and_then(|u| UtcTimestamp::from_unix_parts(u.div_euclid(1_000_000), (u.rem_euclid(1_000_000) as u32) * 1_000))
                .map(|t| t.format_utc_seconds()).unwrap_or_default()
        } else {
            at_raw.clone()
        };
        let dur = {
            let s = pick(v, &["dur", "duration"]);
            if !s.is_empty() { s }
            else if let Some(ms) = v.get("dur_ms").or_else(|| v.get("duration_ms")).and_then(Value::as_f64) {
                if ms >= 1000.0 { format!("{:.2}s", ms / 1000.0) } else { format!("{ms:.1}ms") }
            } else { String::new() }
        };
        TraceRow {
            ts_us, at, at_raw, seat: pick(v, &["seat"]), track: pick(v, &["track"]), cat: pick(v, &["cat", "kind"]),
            name: pick(v, &["name", "event"]), dur, detail: pick(v, &["detail", "details", "note"]), ord,
        }
    }).collect();
    all_rows.sort_by(|a, b| b.ts_us.cmp(&a.ts_us).then_with(|| b.ord.cmp(&a.ord)));

    let all_seats: Vec<String> = all_rows.iter().filter(|r| !r.seat.is_empty() && r.seat != "bones")
        .map(|r| r.seat.clone()).collect::<BTreeSet<_>>().into_iter().take(24).collect();
    let until_us = parse_window_us(&until, now_us);
    let since_us = since_param.as_deref().and_then(|s| parse_window_us(s, until_us.unwrap_or(now_us)));
    let windowed: Vec<&TraceRow> = all_rows.iter().filter(|r| {
        since_us.is_none_or(|m| r.ts_us.is_none_or(|t| t >= m))
            && until_us.is_none_or(|m| r.ts_us.is_none_or(|t| t <= m))
            && (seat.is_empty() || r.seat == seat)
    }).collect();
    let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &windowed { if !r.cat.is_empty() { *by_kind.entry(r.cat.as_str()).or_insert(0) += 1; } }
    let filtered: Vec<&TraceRow> = if cat.is_empty() { windowed.clone() } else { windowed.iter().copied().filter(|r| r.cat == cat).collect() };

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

    let _ = write!(out, r#"<div class="stats"><b>{}</b> events"#, windowed.len());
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
        out.push_str(r#"<div class="scroll"><table class="cols"><tr><th>Time (UTC)</th><th>Seat</th><th>Track</th><th>Kind</th><th>Event</th><th>Duration</th><th>Details</th></tr>"#);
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
/// The Seats page's Mood cell (gen3 mood rollup row, roster.rs `enrich_mood`): the seat's face, its word in the title; a
/// stale reading or none is said in words, never drawn as a face (an old happy face is not a happy seat).
fn mood_cell(r: &Value) -> String {
    let m = &r["mood"];
    if !m.is_object() { return r#"<td class="mood"><span class="sub">-</span></td>"#.into(); }
    let (word, said) = (m["mood"].as_str().unwrap_or(""), m["said"].as_str().unwrap_or(""));
    let ago = m["age_s"].as_u64().map(|a| format!(", {} ago", ago_words(a))).unwrap_or_default();
    let title = if said.is_empty() || said == word { format!("{word}{ago}") } else { format!("{word}: {said}{ago}") };
    if m["level"].is_null() {
        r#"<td class="mood"><span class="sub" title="the seat has not checked in">no reading</span></td>"#.into()
    } else if m["stale"].as_bool() == Some(true) {
        format!(r#"<td class="mood"><span class="sub" title="{}">stale</span></td>"#, esc(&format!("{title}, past mood.fresh_s")))
    } else {
        format!(r#"<td class="mood"><span class="face" title="{}">{}</span></td>"#, esc(&title), esc(m["face"].as_str().unwrap_or("")))
    }
}

fn face_span(f: &str) -> String { if f.is_empty() { String::new() } else { format!(r#"<span class="face">{}</span> "#, esc(f)) } }

fn seat_face(data: &PageData, r: &Value, seat: &str) -> String {
    data.facts.get("faces").and_then(|f| f.get(seat)).and_then(Value::as_str)
        .filter(|face| !face.trim().is_empty()).map_or_else(|| pick(r, &["face"]), str::to_owned)
}

fn clip(s: &str, cap: usize) -> String {
    let Some((idx, _)) = s.char_indices().nth(cap) else { return s.to_owned() };
    format!("{} ...", s[..idx].trim_end_matches(' '))
}

fn tile(href: &str, label: &str, value: &str, sub: &str, cls: &str) -> String {
    format!(r#"<a class="tile {cls}" href="{}" data-home-key="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">{}</span></a>"#, esc(href), esc(label), esc(label), esc(value), free_text(sub))
}

fn same_cli(cmds: &[&str]) -> String {
    let bits = cmds.iter().map(|c| format!("<code>{}</code>", esc(c))).collect::<Vec<_>>().join(", ");
    format!(r#"<p class="same cli">Same facts from the CLI: {bits}</p>"#)
}

fn utc_clock(secs: i64) -> String {
    UtcTimestamp::from_unix_parts(secs, 0).map_or_else(|| "unknown".into(), |ts| {
        let s = ts.format_utc_seconds();
        if s.len() >= 16 { format!("{} {}Z", &s[..10], &s[11..16]) } else { s }
    })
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
fn join_ne(parts: &[&str]) -> String { parts.iter().copied().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ") }

#[cfg(test)]
mod tests {
    use super::{ago_words, draw_trace_row_html, h1_with_age, page_age_s};
    use crate::backing::PageData;
    use serde_json::{json, Map};

    #[test]
    fn ago_words_matches_gen3_units() {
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

    /// The receipt (console-pass.json, a77c9e8430) found the /trace Time column mixing raw epoch floats
    /// ("1797296719.001...") with ISO stamps: a numeric source value used to render verbatim because
    /// `pick` stringifies a JSON number. Every row's Time cell must be ISO, the raw value kept in a title.
    #[test]
    fn trace_time_cell_renders_iso_not_a_raw_epoch_float() {
        let mk = |at_raw: &str, ts_us: Option<i64>| super::TraceRow {
            ts_us, at: at_raw.to_string(), at_raw: at_raw.to_string(),
            seat: "s1".into(), track: String::new(), cat: String::new(),
            name: "e1".into(), dur: String::new(), detail: String::new(), ord: 0,
        };
        // Raw epoch float source (1797296719.001 s = 2026-12-15T01:05:19.001Z): the cell must be ISO,
        // the raw value kept in a title, never shown as the cell text.
        let html = draw_trace_row_html(&mk("1797296719.001", Some(1_797_296_719_001_000)));
        assert!(html.contains("<code>2026-12-15T01:05:19Z</code>"), "epoch float not ISO: {html}");
        assert!(!html.contains("<code>1797296719.001"), "raw epoch leaked into the cell text: {html}");
        assert!(html.contains(r#"title="1797296719.001""#), "raw epoch not kept in the title: {html}");
        // An ISO string source renders itself (unchanged behavior) and carries no redundant title.
        let iso_html = draw_trace_row_html(&mk("2026-12-15T01:05:19Z", Some(1_797_296_719_000_000)));
        assert!(iso_html.contains("<code>2026-12-15T01:05:19Z</code>"), "ISO string regressed: {iso_html}");
        assert!(!iso_html.contains(r#"data-h="Time" title"#), "ISO source should not carry a raw title: {iso_html}");
        // No parseable time at all: the raw is kept in the title, the cell stays empty rather than
        // showing a raw epoch (parse_ts_us gives None only for unparseable sources).
        let none_html = draw_trace_row_html(&mk("nonsense", None));
        assert!(none_html.contains(r#"data-h="Time" title="nonsense""#), "unparseable time lost its title: {none_html}");
        assert!(!none_html.contains("<code>nonsense"), "unparseable time must not render: {none_html}");
    }

    #[test]
    fn page_age_s_reads_facts_or_defaults_to_zero() {
        let mut facts = Map::new();
        facts.insert("age_s".into(), json!(300));
        let d = PageData { state: "ok".into(), sources: Vec::new(), facts };
        assert_eq!(page_age_s(&d), 300);
        assert_eq!(page_age_s(&PageData { state: "ok".into(), sources: Vec::new(), facts: Map::new() }), 0);
    }

    /// Gate 8, 12-16, second walk: /seats has the same class of defect as /on-you. Each seat row's Where and Why
    /// cells are free text (a worktree path, a project), and a narrow width split them between letters. They offer
    /// breaks at their separators now; a short word is untouched.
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
        assert!(plain.contains(">resting</td>") && plain.contains(">/srv/p</td>"), "{plain}");
    }
}
