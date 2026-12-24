
use crate::backing::PageData;
use crate::pages_b2::{arr_field, bopt, fopt, kept_query, now_epoch, qenc, qopt, qv, sopt, sv, unknown_panel, uopt, val_str};
use crate::render::{ago_words, esc, shipped_js, utc_ymdhm};
use crate::{look, navplan};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::LazyLock;

const DRAW_CAP: usize = 2000;
const NOTICE_CAP: usize = 1000;
const ITEM_TEXT_CAP: u64 = 24 * 1024;
const READING_FRESH_S: f64 = 60.0;
const BUCKETS: usize = 60;

const HOOK_ORDER: &[&str] = &[
    "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "PostToolUseFailure", "Stop",
    "StopFailure", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd",
];

const WINDOWS: &[(&str, u64)] = &[("1h", 1), ("6h", 6), ("24h", 24), ("7d", 168)];

static SENSORS_JS: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console_sensors.js")]));

const LIMITS: &[&str] = &[
    "Over-sealing: a line that names any project outside this page's open projects is drawn as its size only, so a line about a non-client project (another team's own, for one) is sealed as if it were a client's.",
    "Not caught: client text that names no seat, room or project of its own is not recognised as a client's and is drawn. The seal reads names from the seat register; it does not read meaning. A closed name under 5 letters seals a chat row by its room or sender, and is not searched for inside other text.",
    "Sealed for every viewer: a seat of another project is sealed whole, for that project's own lead too. The console does not know who is looking.",
    "fab jobs: fabd's rows name the fab client that submitted them, which seats share, so a row is drawn only when it names this seat exactly; on this hub that is none.",
    "Not drawn: tool results the seat asked for, the harness's own reload after a compaction, PreCompact output (it is not in the transcript), and briefs given to a child agent.",
    "Empty by construction: a seat on another node, or on a harness whose transcript is not Claude Code's, reads empty in the fed sections.",
];

pub(crate) const SENSORS_TABS: [(&str, &str); 5] = [
    ("now", "Now"), ("fed", "Fed"), ("rules", "Rules and refusals"), ("readings", "Readings"), ("limits", "Limits"),
];

pub(crate) fn draw_sensors(data: &PageData, query: &Map<String, Value>) -> String {
    let arg_seat = qopt(&data.facts, "seat");
    let query_seat = qopt(query, "seat");
    if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
        let mut out = format!(
            r#"<section class="panel" data-view="sensors"><h1>Seat sensors <span class="pill warn">UNKNOWN</span></h1><div class="sx" data-stream=""><p class="notice warn">{}</p>"#,
            esc(why)
        );
        // A named seat that is not in the register still gets the picker, so the way on is one click.
        if arg_seat.or(query_seat).is_some() { out.push_str(&picker_body(&Value::Object(data.facts.clone()))); }
        out.push_str(&sensors_limits());
        out.push_str("</div></section>");
        return out;
    }

    let facts_doc;
    let root_doc = if let Some(d) = data.facts.get("document") {
        d
    } else {
        facts_doc = Value::Object(data.facts.clone());
        &facts_doc
    };
    let requested = arg_seat.or(query_seat);
    let doc = requested
        .and_then(|s| root_doc.get("by_seat").and_then(|m| m.get(s)))
        .unwrap_or(root_doc);
    let now = fopt(doc, "now").unwrap_or_else(now_epoch);

    let mut seats: Vec<String> = arr_field(doc, "seats").iter().filter_map(|v| v.as_str().map(String::from)).collect();
    if seats.is_empty() {
        for r in arr_field(doc, "sensors") {
            if let Some(s) = sopt(r, "seat") {
                if !seats.iter().any(|x| x == s) { seats.push(s.to_owned()); }
            }
        }
    }
    let seat = requested.or_else(|| sopt(doc, "seat")).unwrap_or("");
    let inner_state = if data.state == "sealed" { "sealed" } else { doc.get("state").and_then(Value::as_str).unwrap_or("ok") };
    let sealed = inner_state == "sealed" || bopt(doc, "sealed");

    if seat.is_empty() {
        return format!(r#"<section class="panel" data-view="sensors"><h1>Seat sensors</h1>{}</section>"#, picker_body(doc));
    }

    let stream = if sealed || doc.get("stream").is_some_and(Value::is_null) {
        String::new()
    } else if let Some(u) = doc.get("stream").and_then(Value::as_str) {
        u.to_owned()
    } else {
        format!("/sensors/{}?stream=1", qenc(seat))
    };

    if inner_state != "ok" {
        let why = doc.get("why").and_then(Value::as_str).unwrap_or("unavailable");
        return format!(
            r#"<section class="panel" data-view="sensors"><h1>Seat sensors: {}</h1><div class="sx" data-stream=""><p class="notice warn">{}</p>{}</div></section>"#,
            esc(seat), esc(why), sensors_limits()
        );
    }

    let on = look::tab_on(&SENSORS_TABS, query);
    let route = format!("/sensors/{}", qenc(seat));
    let keep = kept_query(query, &["seat"]);
    let strip = navplan::experimental_strip("sensors", &route, navplan::Here { route: &route, on: Some(on), keep: &keep });
    let only = query.get("only").and_then(Value::as_str).unwrap_or("all");
    let show_quiet = query.get("quiet").and_then(Value::as_str) == Some("1");
    let has_prior = doc.get("hooks").is_some() || doc.get("records").is_some() || doc.get("readings").is_some();
    let body = match on {
        "fed" if has_prior => fed_body(doc, now, only, show_quiet, &route),
        "fed" => flat_fed(doc, seat, now, only),
        "rules" => rules_body(doc, now),
        "readings" => readings_body(doc, now),
        "limits" => limits_body(doc),
        _ => now_body(doc, now),
    };
    let read_age = fopt(doc, "age_s")
        .or_else(|| doc.get("feed").and_then(|f| fopt(f, "read_at")).map(|t| (now - t).max(0.0)))
        .unwrap_or(0.0);
    let live = format!(
        r#"<p class="meta">read {} ago · <b>{}</b> <span class="link" id="sx-link"></span><span id="sx-state">static: this page redraws when you come back to it</span></p>"#,
        ago_words(read_age.max(0.0) as u64), esc(seat)
    );
    let script = if stream.is_empty() { String::new() } else { format!("<script>{}</script>", SENSORS_JS.as_str()) };
    format!(
        r#"<section class="panel" data-view="sensors">{strip}<div class="sx" data-stream="{}">{live}{}{script}</div></section>"#,
        esc(&stream), look::sheet(on, &body)
    )
}

/// The picker `/sensors` opens on: the most recently fed seats as one-tap links, then every open seat in a select,
/// most recently fed first. `picker` rows carry `last_fed`; a read without them lists the roster by name.
fn picker_body(doc: &Value) -> String {
    let now = fopt(doc, "now").unwrap_or_else(now_epoch);
    let mut rows: Vec<(String, Option<f64>, String)> = arr_field(doc, "picker").iter().filter_map(|p| {
        Some((sopt(p, "seat")?.to_owned(), p.get("last_fed").and_then(Value::as_f64), sopt(p, "project").unwrap_or("").to_owned()))
    }).collect();
    if rows.is_empty() {
        rows = arr_field(doc, "seats").iter().filter_map(|s| s.as_str().map(|s| (s.to_owned(), None, String::new()))).collect();
    }
    rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(&b.0)));
    if rows.is_empty() {
        return r#"<p class="notice">No seats registered.</p>"#.to_owned();
    }
    let mut out = String::from(r#"<p class="sub">Most recently fed:</p><div class="chips">"#);
    for (seat, _, _) in rows.iter().take(8) {
        let _ = write!(out, r#"<a class="pill" href="/sensors/{}">{}</a>"#, esc(&qenc(seat)), esc(seat));
    }
    out.push_str("</div>");
    let other = uopt(doc, "other_seats").unwrap_or(0);
    if other > 0 {
        let _ = write!(out, r#"<p class="sub">{} seats of other projects are not listed.</p>"#, other);
    }
    let _ = write!(out, r#"<form class="find" method="get" action="/sensors"><label for="sx-seat">Seat</label> <select name="seat" id="sx-seat">"#);
    for (seat, fed, project) in &rows {
        let when = fed.map_or_else(|| "never fed".to_owned(), |t| format!("fed {} ago", ago_words((now - t).max(0.0) as u64)));
        let proj = if project.is_empty() { String::new() } else { format!(" · {project}") };
        let _ = write!(out, r#"<option value="{}">{} — {}{}</option>"#, esc(&qenc(seat)), esc(seat), esc(&when), esc(&proj));
    }
    out.push_str(r#"</select> <button type="submit">Open</button></form>"#);
    out
}

/// The feed's own meta line: session, transcript, bytes read, items held, and why either did not read.
fn feed_meta(doc: &Value) -> String {
    let b = doc.get("binding");
    let feed = doc.get("feed");
    let feedline = meta_pairs(&[
        ("session", b.and_then(|x| x.get("session")).map(val_str)),
        ("transcript", b.and_then(|x| x.get("transcript")).map(val_str)),
        ("read so far", feed.and_then(|x| x.get("read_bytes")).and_then(Value::as_u64).map(size_str)),
        ("items held", feed.and_then(|x| x.get("items_held")).map(val_str)),
    ]);
    let said: Vec<&str> = [b.and_then(|x| x.get("why")).and_then(Value::as_str), feed.and_then(|x| x.get("why")).and_then(Value::as_str)]
        .into_iter().flatten().filter(|s| !s.is_empty()).collect();
    if feedline.is_empty() && said.is_empty() { return String::new(); }
    let mut out = format!(r#"<p class="meta">{feedline}"#);
    if !said.is_empty() { let _ = write!(out, r#" <span class="why">{}</span>"#, esc(&said.join(" "))); }
    out.push_str("</p>");
    out
}

/// Now: what the seat was last fed, the bytes each hook point put in, the rules its turns sent and held, and the
/// latest refusals — the four answers, with the detail one tab away.
fn now_body(doc: &Value, now: f64) -> String {
    let mut out = feed_meta(doc);
    let records = doc.get("records");
    if let Some(st) = records.and_then(|r| r.get("state")) {
        let (_cls, html) = state_channel(st, now);
        out.push_str(&html);
    }
    let hooks = arr_field(doc, "hooks");
    let ats = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
    let last_fed = hooks.iter().filter_map(|h| ats(h, "last_at"))
        .chain(arr_field(doc, "chat").iter().filter_map(|c| ats(c, "at")))
        .chain(arr_field(doc, "notices").iter().filter_map(|i| ats(i, "at")))
        .chain(arr_field(doc, "prompts").iter().filter_map(|i| ats(i, "at")))
        .chain(doc.get("spawn").and_then(|s| ats(s, "at")))
        .chain(doc.get("feed").and_then(|f| ats(f, "last_fed")))
        .fold(None, |acc: Option<f64>, t| Some(acc.map_or(t, |a| a.max(t))));
    let _ = write!(
        out,
        r#"<h2>Last fed</h2><p>{}</p>"#,
        last_fed.map_or_else(|| "nothing held in the transcript tail".to_owned(), |t| format!("{} ago ({})", ago_words((now - t).max(0.0) as u64), look::moment(t)))
    );
    if !hooks.is_empty() {
        let mut rows = String::new();
        for h in hooks {
            let last = h.get("last_at").and_then(Value::as_f64);
            let _ = write!(
                rows,
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(sv(h, "event")), uopt(h, "count").unwrap_or(0), size_str(uopt(h, "bytes").unwrap_or(0)),
                last.map_or_else(|| "-".into(), |t| format!("{} ago", ago_words((now - t).max(0.0) as u64)))
            );
        }
        out.push_str(r#"<h2>Bytes by hook <small>what each hook point put into the context, in the items held</small></h2><div class="scroll"><table class="cols"><tr><th>Hook</th><th>Items</th><th>Bytes</th><th>Last</th></tr>"#);
        out.push_str(&rows);
        out.push_str("</table></div>");
    }
    if let Some(rules) = records.and_then(|r| r.get("rules")) {
        let val = rules.get("value");
        let at_least = val.and_then(|v| v.get("at_least")).and_then(Value::as_bool) == Some(true);
        let mark = |n: Option<u64>| n.map_or_else(|| "not read".to_owned(), |n| format!("{n}{}", if at_least { " (at least)" } else { "" }));
        let _ = write!(
            out,
            r#"<h2>Rules <small>store notes this seat's turns fired and held back, last 24 h</small></h2><p>sent {}, held back {} — <a href="{}">the turns behind it</a></p>"#,
            mark(val.and_then(|v| uopt(v, "fired"))), mark(val.and_then(|v| uopt(v, "held"))),
            esc(&format!("/sensors/{}?tab=rules", qenc(sopt(doc, "seat").unwrap_or(""))))
        );
    }
    if let Some(refusals) = records.and_then(|r| r.get("refusals")) {
        let rows = refusals.get("value").and_then(|v| v.get("rows")).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let mut list = String::new();
        for r in rows.iter().rev().take(6) {
            let why: String = r.get("why").and_then(Value::as_str).unwrap_or("(no reason text kept)").chars().take(160).collect();
            let _ = write!(
                list,
                "<li>{} · guard {} · rung {} — {}</li>",
                esc(&r.get("ts").map(val_str).unwrap_or_default()),
                esc(&r.get("guard").map(val_str).unwrap_or_default()),
                esc(&r.get("reason").map(val_str).unwrap_or_default()),
                esc(&why)
            );
        }
        // An unreadable or empty ledger is still the latest word on refusals: say its why, never a silent gap.
        if list.is_empty() {
            let why = refusals.get("why").and_then(Value::as_str).unwrap_or("no refusal in the ledger's tail");
            let _ = write!(out, r#"<h2>Refusals <small>the ledger's newest</small></h2><p class="why">{}</p>"#, esc(why));
        } else {
            let _ = write!(out, r#"<h2>Refusals <small>the ledger's newest {}</small></h2><ul class="lines">{list}</ul>"#, rows.len().min(6));
        }
    }
    out
}

/// Fed: the hook ladder, then every channel the feed held — hooks with their newest items, chat rows, notices,
/// prompts and the spawn reading — with the quiet-hook and stale filters.
fn fed_body(doc: &Value, now: f64, only: &str, show_quiet: bool, route: &str) -> String {
    let mut out = String::new();
    let hooks = arr_field(doc, "hooks");
    out.push_str(&draw_ladder(hooks));
    out.push_str(&fed_filter(only, show_quiet, route));
    out.push_str(r#"<div class="rack">"#);

    let mut push_ch = |cat: &str, (cls, html): (String, String)| {
        if keep_ch(only, cat, &cls) { out.push_str(&html); }
    };
    let mut quiet = Vec::new();
    for h in hooks {
        let count = uopt(h, "count").unwrap_or(0);
        if count == 0 { quiet.push(sv(h, "event")); }
        if count > 0 || show_quiet { push_ch("hooks", hook_channel(h, now)); }
    }
    push_ch("fed", chat_channel(arr_field(doc, "chat"), now));
    push_ch("fed", items_channel("Task notifications", "the harness, when a beacon, subagent or background shell ends", arr_field(doc, "notices"), now));
    push_ch("fed", items_channel("Prompts", "a person, or a program typing into the pane", arr_field(doc, "prompts"), now));
    push_ch("fed", spawn_channel(doc.get("spawn"), now));
    out.push_str("</div>");

    if !quiet.is_empty() && !show_quiet {
        let list = quiet.iter().map(|e| format!("Hook: {}", esc(e))).collect::<Vec<_>>().join(", ");
        let _ = write!(out, r#"<p class="meta quiet">Quiet in the items held: {list}. Each answers through the hook body dispatcher.</p>"#);
    }
    out
}

/// The Fed tab's filter line: all / hooks / stale, and the quiet-hook toggle; `only` and `quiet` ride the tab strip's
/// `keep`, so the links stay on this tab.
fn fed_filter(only: &str, show_quiet: bool, route: &str) -> String {
    let href = |only: &str, quiet: bool| {
        let mut qs = vec!["tab=fed".to_owned()];
        if only != "all" { qs.push(format!("only={}", qenc(only))); }
        if quiet { qs.push("quiet=1".into()); }
        format!("{route}?{}", qs.join("&"))
    };
    let mut out = String::from(r#"<p class="meta">Filter: "#);
    for (k, label) in [("all", "all"), ("hooks", "hooks"), ("stale", "stale/unknown")] {
        if k == only { let _ = write!(out, "<b>{label}</b> "); }
        else { let _ = write!(out, r#"<a href="{}">{label}</a> "#, esc(&href(k, show_quiet))); }
    }
    let _ = write!(out, r#"&middot; <a href="{}">{}</a></p>"#, esc(&href(only, !show_quiet)), if show_quiet { "hide quiet hooks" } else { "show quiet hooks" });
    out
}

fn flat_fed(doc: &Value, seat: &str, now: f64, only: &str) -> String {
    let mut out = String::new();
    draw_sensors_flat(&mut out, doc, seat, now, only);
    out
}

/// Rules and refusals: the store rules' fired/held turns, the friction ledger's refusals, and the hook rungs.
fn rules_body(doc: &Value, now: f64) -> String {
    let mut out = String::new();
    let records = doc.get("records");
    if let Some(rules) = records.and_then(|r| r.get("rules")) { let (_c, html) = rules_channel(rules, now); out.push_str(&html); }
    if let Some(refusals) = records.and_then(|r| r.get("refusals")) { let (_c, html) = refusals_channel(refusals, now); out.push_str(&html); }
    if let Some(rungs) = records.and_then(|r| r.get("rungs")).and_then(Value::as_array) {
        out.push_str(&rungs_table(rungs));
    }
    out
}

/// Readings: every reading this console can answer, then one line naming what is not connected.
fn readings_body(doc: &Value, now: f64) -> String {
    let mut out = String::from(r#"<div class="rack">"#);
    for r in arr_field(doc, "readings") {
        let (_cls, html) = reading_channel(r, now);
        out.push_str(&html);
    }
    out.push_str("</div>");
    let off = arr_field(doc, "readings_off");
    if !off.is_empty() {
        let names: Vec<String> = off.iter().map(|r| {
            let verb = sopt(r, "verb").unwrap_or("");
            if verb.is_empty() { sv(r, "name").to_owned() } else { format!("{} ({verb})", sv(r, "name")) }
        }).collect();
        let _ = write!(out, r#"<p class="sub">Not connected: {}. Each answers from a shell; this console has no binding for them.</p>"#, esc(&names.join(", ")));
    }
    out
}

/// Limits: what this page does not read or cannot prove, and where the same facts come from.
fn limits_body(doc: &Value) -> String {
    let mut out = feed_meta(doc);
    let _ = write!(out, r#"<h2>Known limits ({})</h2><ul class="lines">{}</ul>"#, LIMITS.len(), sensors_limits_items());
    out.push_str(r#"<p class="same cli">Same facts: <code>?format=json</code> on this page; the transcript named above; <code>fleet q NAME</code> for each kernel reading.</p>"#);
    out
}

fn draw_sensors_flat(out: &mut String, doc: &Value, seat: &str, now: f64, only: &str) {
    let items = doc.get("sensors").or_else(|| doc.get("rows")).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    out.push_str(r#"<div class="rack">"#);
    let mut drawn = 0usize;
    for item in items {
        let s = item.get("seat").and_then(Value::as_str).unwrap_or("");
        if !seat.is_empty() && !s.is_empty() && s != seat { continue; }
        let status = item.get("status").or_else(|| item.get("state")).and_then(Value::as_str).unwrap_or("unknown");
        let extra_cls = match status {
            "stale" | "stalled" => "stale",
            "unknown" | "down" | "error" => "unknown",
            "quiet" | "idle" => "quiet",
            "sealed" => "sealed",
            _ => "",
        };
        let at = item.get("at").and_then(Value::as_f64).or_else(|| (extra_cls != "unknown").then_some(now));
        let meta = meta_pairs(&[
            ("status", Some(status.to_owned())),
            ("context", item.get("context_pct").or_else(|| item.get("context")).map(val_str).filter(|v| !v.is_empty()).map(|v| format!("{v}%"))),
        ]);
        let note = item.get("note").or_else(|| item.get("summary")).or_else(|| item.get("text")).and_then(Value::as_str).unwrap_or("");
        let body = if note.is_empty() { r#"<p class="meta">empty</p>"#.into() } else { pre_box(note, DRAW_CAP) };
        let (cls, html) = channel_box(&format!("Seat feed: {}", if s.is_empty() { "seat" } else { s }), &meta, now, at, Some(READING_FRESH_S), &body, extra_cls);
        if keep_ch(only, "readings", &cls) { out.push_str(&html); drawn += 1; }
    }
    if drawn == 0 {
        out.push_str(r#"<p class="meta">No sensor readings available.</p>"#);
    }
    out.push_str("</div>");
}

fn keep_ch(only: &str, cat: &str, cls: &str) -> bool {
    match only {
        "hooks" => cat == "hooks",
        "readings" => cat == "readings",
        "stale" => cls.contains("stale") || cls.contains("unknown"),
        _ => true,
    }
}

fn draw_ladder(hooks: &[Value]) -> String {
    let rows: Vec<(&str, u64)> = hooks.iter().filter_map(|h| {
        let ev = h.get("event").and_then(Value::as_str)?;
        HOOK_ORDER.contains(&ev).then_some((ev, h.get("bytes").and_then(Value::as_u64).unwrap_or(0)))
    }).collect();
    if rows.is_empty() { return String::new(); }
    let top = rows.iter().map(|&(_, n)| n).max().unwrap_or(1).max(1);
    let (mut bars, mut keys) = (String::new(), String::new());
    for (ev, n) in rows {
        let h = ((100 * n) / top).max(2);
        let z = if n == 0 { "z" } else { "" };
        let sz = size_str(n);
        let _ = write!(bars, r#"<i class="{z}" style="height:{h}%" title="{}: {sz}"></i>"#, esc(ev));
        let _ = write!(keys, "<span>{} {sz}</span>", esc(ev));
    }
    format!(r#"<div class="ladder" aria-label="bytes fed by hook point">{bars}</div><div class="ladderk">{keys}</div>"#)
}

fn channel_box(title: &str, meta: &str, now: f64, at: Option<f64>, fresh_s: Option<f64>, body: &str, extra_cls: &str) -> (String, String) {
    let fresh = match at {
        None => if fresh_s.is_none() { "quiet" } else { "unknown" },
        Some(t) => if fresh_s.is_some_and(|f| now - t > f) { "stale" } else { "" },
    };
    let cls = if extra_cls.is_empty() || extra_cls == fresh {
        fresh.to_owned()
    } else if fresh.is_empty() {
        extra_cls.to_owned()
    } else {
        format!("{fresh} {extra_cls}")
    };
    let cls_attr = if cls.is_empty() { "ch".into() } else { format!("ch {cls}") };
    let age = match at {
        None => if fresh_s.is_none() { "nothing held".into() } else { "no reading".into() },
        Some(t) => format!("{} old{}", sensor_ago(now, Some(t)), if cls.contains("stale") { ", stale" } else { "" }),
    };
    let html = format!(
        r#"<section class="{cls_attr}"><header><b>{}</b><span class="meta">{meta}</span><span class="age">{}</span></header>{body}</section>"#,
        esc(title), esc(&age)
    );
    (cls, html)
}

fn state_channel(st: &Value, now: f64) -> (String, String) {
    let meta = meta_pairs(&[
        ("producer", st.get("producer").map(val_str)),
        ("called by", st.get("caller").map(val_str)),
    ]);
    let val = st.get("value").and_then(Value::as_str).unwrap_or("");
    if st.get("state").and_then(Value::as_str) != Some("ok") || val.is_empty() {
        let why = st.get("why").and_then(Value::as_str).unwrap_or("no state line now: no kernel, or this session is not mapped to a seat");
        return channel_box("State line, now", &meta, now, None, Some(60.0), &format!(r#"<p class="why">{}</p>"#, esc(why)), "unknown");
    }
    let mut body = pre_box(val, DRAW_CAP);
    for p in st.get("parts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
        if let Some(a) = p.as_array() {
            let (txt, lab, prod) = (
                a.first().map(val_str).unwrap_or_default(),
                a.get(1).and_then(Value::as_str).unwrap_or("unlabelled"),
                a.get(2).and_then(Value::as_str).unwrap_or("no part pattern names this"),
            );
            let _ = write!(body, r#"<div class="ln"><span title="{}">{}</span><span>{}</span></div>"#, esc(prod), esc(lab), esc(&txt));
        }
    }
    let _ = write!(body, r#"<p class="meta">{} bytes into the context at a typed prompt</p>"#, val.len());
    channel_box("State line, now", &meta, now, st.get("at").and_then(Value::as_f64), Some(60.0), &body, "")
}

fn hook_channel(h: &Value, now: f64) -> (String, String) {
    let ev = h.get("event").and_then(Value::as_str).unwrap_or("hook");
    let items = h.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let mut body = String::new();
    for it in items.iter().rev() {
        let at = it.get("at").and_then(Value::as_f64);
        let new_cls = if at.is_some_and(|t| now - t < 20.0) { " new" } else { "" };
        let name = it.get("name").and_then(Value::as_str).unwrap_or(ev);
        let bytes = it.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let elided = it.get("elided").and_then(Value::as_u64).filter(|&n| n > 0)
            .map(|n| format!(", hook command elided ({})", size_str(n))).unwrap_or_default();
        let cut = if it.get("cut").and_then(Value::as_bool) == Some(true) {
            format!(", cut at {} when held", size_str(ITEM_TEXT_CAP))
        } else { String::new() };
        let text = it.get("text").and_then(Value::as_str).unwrap_or("");
        let _ = write!(body, r#"<div class="item{new_cls}"><p class="meta">{} {} ago, {}{elided}{cut}</p>{}"#,
            esc(name), sensor_ago(now, at), size_str(bytes), pre_box(text, DRAW_CAP));
        for pt in it.get("parts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
            if let Some(a) = pt.as_array() {
                let tag = a.first().and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("(untagged)");
                let paths: Vec<&str> = a.get(1).and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                let title = if paths.is_empty() { "no file writes this tag".into() } else { paths.join(", ") };
                let short = if paths.is_empty() { "-".into() } else if paths.len() > 1 { format!("{} +{}", paths[0], paths.len() - 1) } else { paths[0].to_owned() };
                let n = a.get(2).and_then(Value::as_u64).unwrap_or(0);
                let _ = write!(body, r#"<div class="ln"><span title="{}">{}</span><span>{}, {}</span></div>"#, esc(&title), esc(tag), esc(&short), size_str(n));
            }
        }
        body.push_str("</div>");
    }
    if body.is_empty() { body = r#"<p class="meta">nothing from this hook point in the items held</p>"#.into(); }
    let count = h.get("count").and_then(Value::as_u64).unwrap_or(0);
    let bytes = h.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let meta = meta_pairs(&[
        ("body", h.get("producer").map(val_str)),
        ("held", Some(format!("{count}, {}", size_str(bytes)))),
    ]);
    let cls = match h.get("status").and_then(Value::as_str) {
        Some("stale") => "stale",
        Some("quiet") => "quiet",
        _ => "",
    };
    channel_box(&format!("Hook: {ev}"), &meta, now, h.get("last_at").and_then(Value::as_f64), None, &body, cls)
}

fn chat_channel(rows: &[Value], now: f64) -> (String, String) {
    let mut body = String::new();
    for c in rows.iter().rev() {
        let at = c.get("at").and_then(Value::as_f64);
        let new_cls = if at.is_some_and(|t| now - t < 20.0) { " new" } else { "" };
        let via = if c.get("sealed").and_then(Value::as_bool) == Some(true) {
            String::new()
        } else {
            format!("carried by {}, ", esc(c.get("wake").and_then(Value::as_str).unwrap_or("")))
        };
        let bytes = c.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let text = c.get("text").and_then(Value::as_str).unwrap_or("");
        let _ = write!(body, r#"<div class="item{new_cls}"><p class="meta">{} ago, {via}{}</p>{}</div>"#,
            sensor_ago(now, at), size_str(bytes), pre_box(text, DRAW_CAP));
    }
    if body.is_empty() { body = r#"<p class="meta">no chat row in the items held</p>"#.into(); }
    let last = rows.last().and_then(|c| c.get("at")).and_then(Value::as_f64);
    let meta = meta_pairs(&[("producer", Some("chat wake delivery, by the chat-delivery rung".into()))]);
    channel_box("Chat rows as delivered", &meta, now, last, None, &body, "")
}

fn items_channel(title: &str, who: &str, items: &[Value], now: f64) -> (String, String) {
    let mut body = String::new();
    for i in items.iter().rev() {
        let at = i.get("at").and_then(Value::as_f64);
        let new_cls = if at.is_some_and(|t| now - t < 20.0) { " new" } else { "" };
        let name = i.get("name").and_then(Value::as_str).unwrap_or("");
        let bytes = i.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let text = i.get("text").and_then(Value::as_str).unwrap_or("");
        let _ = write!(body, r#"<div class="item{new_cls}"><p class="meta">{}, {} ago, {}</p>{}</div>"#,
            esc(name), sensor_ago(now, at), size_str(bytes), pre_box(text, NOTICE_CAP));
    }
    if body.is_empty() { body = r#"<p class="meta">none in the items held</p>"#.into(); }
    let last = items.last().and_then(|i| i.get("at")).and_then(Value::as_f64);
    channel_box(title, &meta_pairs(&[("producer", Some(who.into()))]), now, last, None, &body, "")
}

fn spawn_channel(spawn: Option<&Value>, now: f64) -> (String, String) {
    let s = spawn.filter(|v| v.is_object());
    let body = s.and_then(|v| v.get("text")).and_then(Value::as_str)
        .map_or_else(|| r#"<p class="meta">no spawn in the items held</p>"#.into(), |t| pre_box(t, DRAW_CAP));
    let meta = meta_pairs(&[("producer", Some("capacity-note hook rung, at PreToolUse:Agent".into()))]);
    channel_box("Pool and account reading at a spawn", &meta, now, s.and_then(|v| v.get("at")).and_then(Value::as_f64), None, &body, "")
}

fn rules_channel(rules: &Value, now: f64) -> (String, String) {
    let val = rules.get("value");
    let turns = val.and_then(|v| v.get("turns")).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let mut body = String::new();
    for t in turns.iter().rev() {
        let held = t.get("withheld").and_then(Value::as_object).map(|m| {
            m.iter().filter_map(|(k, v)| {
                let ids: Vec<String> = v.as_array()?.iter().map(val_str).filter(|s| !s.is_empty()).collect();
                (!ids.is_empty()).then(|| format!("{k}: {}", ids.join(", ")))
            }).collect::<Vec<_>>().join("; ")
        }).unwrap_or_default();
        let fired = t.get("fired").and_then(Value::as_array)
            .map(|a| a.iter().map(val_str).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        let _ = write!(
            body,
            r#"<div class="item"><p class="meta">turn {}, {} ago, woken by {}, {} already in context</p><pre>fired: {}
held back: {}</pre></div>"#,
            esc(&t.get("turn").map(val_str).unwrap_or_default()),
            sensor_ago(now, t.get("t").and_then(Value::as_f64)),
            esc(&t.get("arrival").map(val_str).unwrap_or_default()),
            esc(&t.get("in_context").map(val_str).unwrap_or_else(|| "0".into())),
            esc(if fired.is_empty() { "-" } else { &fired }),
            esc(if held.is_empty() { "-" } else { &held })
        );
    }
    if body.is_empty() {
        let why = rules.get("why").and_then(Value::as_str).unwrap_or("no turn recorded in 24 h");
        body = format!(r#"<p class="why">{}</p>"#, esc(why));
    }
    let meta = meta_pairs(&[
        ("producer", rules.get("producer").map(val_str)),
        ("written by", Some("hook firelog recorder".into())),
        ("file", val.and_then(|v| v.get("path")).map(val_str)),
    ]);
    let extra = if rules.get("state").and_then(Value::as_str) != Some("ok") { "unknown" } else { "" };
    channel_box("Store rules fired and held back", &meta, now, turns.last().and_then(|t| t.get("t")).and_then(Value::as_f64), None, &body, extra)
}

fn refusals_channel(refusals: &Value, now: f64) -> (String, String) {
    let val = refusals.get("value");
    let rows = val.and_then(|v| v.get("rows")).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let mut body = String::new();
    for r in rows.iter().rev() {
        let why = r.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("(no reason text kept)");
        let _ = write!(
            body, r#"<div class="item"><p class="meta">{}, guard {}, rung {}</p>{}</div>"#,
            esc(&r.get("ts").map(val_str).unwrap_or_default()),
            esc(&r.get("guard").map(val_str).unwrap_or_default()),
            esc(&r.get("reason").map(val_str).unwrap_or_default()),
            pre_box(why, DRAW_CAP)
        );
    }
    if body.is_empty() {
        body = refusals.get("why").and_then(Value::as_str)
            .map_or_else(|| r#"<p class="meta">no refusal in the ledger's tail</p>"#.into(), |w| format!(r#"<p class="why">{}</p>"#, esc(w)));
    }
    let meta = meta_pairs(&[
        ("ledger", val.and_then(|v| v.get("path")).map(val_str)),
        ("written by", Some("hook judge, friction gate recorder".into())),
    ]);
    let extra = if refusals.get("state").and_then(Value::as_str) != Some("ok") { "unknown" } else { "" };
    channel_box("Refusals guards gave this seat", &meta, now, rows.last().and_then(|r| r.get("at")).and_then(Value::as_f64), None, &body, extra)
}

fn reading_channel(r: &Value, now: f64) -> (String, String) {
    let text = r.get("text").and_then(Value::as_str).unwrap_or("");
    let mut body = if text.is_empty() { String::new() } else { pre_box(text, DRAW_CAP) };
    if let Some(why) = r.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let _ = write!(body, r#"<p class="why">{}</p>"#, esc(why));
    }
    if body.is_empty() { body = r#"<p class="meta">empty</p>"#.into(); }
    let meta = meta_pairs(&[
        ("verb", r.get("verb").map(val_str)),
        ("producer", r.get("producer").map(val_str)),
        ("bytes", (!text.is_empty()).then(|| text.len().to_string())),
    ]);
    let extra = if r.get("state").and_then(Value::as_str) != Some("ok") { "unknown" } else { "" };
    let name = r.get("name").and_then(Value::as_str).unwrap_or("reading");
    // A reading that says how long it stays fresh (its timer's interval) is held to that; the rest to the live ones' minute.
    let at = r.get("at").and_then(Value::as_f64);
    let fresh_s = match r.get("fresh_s") {
        None => Some(READING_FRESH_S),
        Some(own) => own.as_f64().or_else(|| at.is_none().then_some(READING_FRESH_S)),
    };
    channel_box(&format!("Reading: {name}"), &meta, now, at, fresh_s, &body, extra)
}

fn rungs_table(rungs: &[Value]) -> String {
    let mut rows = String::new();
    for r in rungs {
        let live = r.get("live").and_then(Value::as_bool).unwrap_or(false);
        let on = r.get("on").and_then(Value::as_array)
            .map(|a| a.iter().map(val_str).collect::<Vec<_>>().join(", "))
            .unwrap_or_else(|| "not loaded here".into());
        let refused = r.get("refused").and_then(Value::as_u64).filter(|&n| n > 0).map(|n| n.to_string()).unwrap_or_default();
        let _ = write!(
            rows, r#"<tr><td class="{}">{}</td><td>{}</td><td>{}</td><td>{refused}</td></tr>"#,
            if live { "" } else { "off" }, esc(&r.get("name").map(val_str).unwrap_or_default()),
            if live { "on" } else { "off" }, esc(&on)
        );
    }
    format!(r#"<h2>Hook rungs <small>every file in fleetd/hooks/rungs: on when judge.rungs names it; refusals are this seat's in the ledger's tail</small></h2><table><tr><th>rung</th><th>judge.rungs</th><th>reads</th><th>refused</th></tr>{rows}</table>"#)
}

fn sensors_limits_items() -> String {
    LIMITS.iter().map(|t| format!("<li>{}</li>", esc(t))).collect()
}

fn sensors_limits() -> String {
    format!(r#"<details class="limits"><summary>Known limits ({})</summary><ul>{}</ul></details>"#, LIMITS.len(), sensors_limits_items())
}


struct SeatObs { seat: String, project: String, family: String, running: f64, available: f64, peak: f64 }
struct SampleSnap { at: f64, seats: Vec<SeatObs>, unknown: Vec<(String, String)>, modes: BTreeMap<String, String> }
#[derive(Clone)]
struct BucketPt { t: f64, running: f64, available: f64, unknown: f64, mode: Option<String> }
#[derive(Clone, Default)]
struct BucketAcc { r: f64, a: f64, u: f64, n: usize, mode: Option<String> }
struct FamSeries { fam: String, pts: Vec<Option<BucketPt>>, mr: f64, ma: f64, pct: Option<f64>, mode: Option<String> }
struct SeatSummary { seat: String, proj: String, fam: String, mr: f64, ma: f64, pct: Option<f64>, peak: f64 }

pub(crate) fn draw_utilization(data: &PageData, query: &Map<String, Value>) -> String {
    if data.state == "unknown" {
        return unknown_panel("utilization", "Utilization", data);
    }

    let req_h = match qv(query, "h") { "" => "24h", h => h };
    let (win_word, hours) = WINDOWS.iter().copied().find(|&(w, _)| w == req_h).unwrap_or(("24h", 24));
    let fam_filter = qopt(query, "family");
    let proj_filter = qopt(query, "project");

    let raw = data.facts.get("rows").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let (samples, now, newest_age_s) = parse_utilization_rows(raw);

    let span = (hours * 3600) as f64;
    let win_start = now - span;
    let in_win: Vec<&SampleSnap> = samples.iter().filter(|s| s.at >= win_start && s.at <= now).collect();
    let start = in_win.first().map(|s| s.at.max(win_start)).unwrap_or(win_start);
    let step = ((now - start) / BUCKETS as f64).max(1.0);
    let covered_s = (now - start).max(0.0).round() as u64;

    let (mut all_fams, mut all_projs) = (BTreeSet::new(), BTreeSet::new());
    for s in &in_win {
        for x in &s.seats { all_fams.insert(x.family.clone()); all_projs.insert(x.project.clone()); }
        for (p, f) in &s.unknown { all_projs.insert(p.clone()); all_fams.insert(f.clone()); }
    }

    let mut fam_buckets: BTreeMap<String, Vec<BucketAcc>> = BTreeMap::new();
    let mut proj_sum: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let mut seat_sum: BTreeMap<String, (String, String, f64, f64, usize, f64)> = BTreeMap::new();

    for s in &in_win {
        let bi = (((s.at - start) / step).max(0.0) as usize).min(BUCKETS - 1);
        let mut per_fam: BTreeMap<&str, (f64, f64, f64)> = BTreeMap::new();
        for x in &s.seats {
            if fam_filter.is_some_and(|f| f != x.family) || proj_filter.is_some_and(|p| p != x.project) { continue; }
            let e = per_fam.entry(&x.family).or_default();
            e.0 += x.running; e.1 += x.available;
            let ps = proj_sum.entry(x.project.clone()).or_default();
            ps.0 += x.running; ps.1 += x.available;
            let ss = seat_sum.entry(x.seat.clone()).or_insert_with(|| (x.project.clone(), x.family.clone(), 0.0, 0.0, 0, 0.0));
            ss.2 += x.running; ss.3 += x.available; ss.4 += 1; ss.5 = ss.5.max(x.peak);
        }
        for (p, f) in &s.unknown {
            if fam_filter.is_some_and(|ff| ff != f) || proj_filter.is_some_and(|pp| pp != p) { continue; }
            per_fam.entry(f).or_default().2 += 1.0;
        }
        for (fam, (r, a, u)) in per_fam {
            let slots = fam_buckets.entry(fam.to_owned()).or_insert_with(|| vec![BucketAcc::default(); BUCKETS]);
            let b = &mut slots[bi];
            b.r += r; b.a += a; b.u += u; b.n += 1;
            let mode = s.modes.get(fam).or_else(|| (fam == "anthropic").then(|| s.modes.get("claude")).flatten());
            if let Some(m) = mode { b.mode = Some(m.clone()); }
        }
    }

    let mut families: Vec<FamSeries> = Vec::new();
    for (fam, slots) in fam_buckets {
        let mut pts = Vec::with_capacity(BUCKETS);
        let (mut sum_r, mut sum_a, mut seen, mut last_mode) = (0.0, 0.0, 0usize, None);
        for (i, b) in slots.into_iter().enumerate() {
            if b.n == 0 { pts.push(None); continue; }
            let nf = b.n as f64;
            let (mr, ma, mu) = (b.r / nf, b.a / nf, b.u / nf);
            sum_r += mr; sum_a += ma; seen += 1;
            if b.mode.is_some() { last_mode = b.mode.clone(); }
            pts.push(Some(BucketPt { t: start + (i as f64 + 0.5) * step, running: mr, available: ma, unknown: mu, mode: b.mode }));
        }
        if seen > 0 {
            let pct = (sum_a > 0.0).then_some(100.0 * sum_r / sum_a);
            families.push(FamSeries { fam, pts, mr: sum_r / seen as f64, ma: sum_a / seen as f64, pct, mode: last_mode });
        }
    }
    families.sort_by(|a, b| b.ma.total_cmp(&a.ma).then_with(|| a.fam.cmp(&b.fam)));

    let n_rows = in_win.len().max(1) as f64;
    let mut projects_util: Vec<(String, f64, f64, Option<f64>)> = proj_sum.into_iter()
        .map(|(p, (r, a))| (p, r / n_rows, a / n_rows, (a > 0.0).then_some(100.0 * r / a))).collect();
    projects_util.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let mut seats_util: Vec<SeatSummary> = seat_sum.into_iter()
        .map(|(seat, (proj, fam, r, a, n, peak))| {
            let nf = n.max(1) as f64;
            SeatSummary { seat, proj, fam, mr: r / nf, ma: a / nf, pct: (a > 0.0).then_some(100.0 * r / a), peak }
        }).collect();
    seats_util.sort_by(|a, b| b.ma.total_cmp(&a.ma).then_with(|| a.seat.cmp(&b.seat)));

    let read_age = ago_words(newest_age_s.unwrap_or(0));
    let mut out = String::with_capacity(4096);
    let _ = write!(
        out,
        r#"<section class="panel" data-view="utilization"><h1>Utilization <small>lane capacity across the fleet and how much of it runs, read {read_age} ago</small></h1>"#
    );

    let picks = WINDOWS.iter().map(|&(w, _)| {
        if w == win_word { format!("<b>{w}</b>") } else { format!(r#"<a href="{}">{w}</a>"#, util_link(w, fam_filter, proj_filter)) }
    }).collect::<Vec<_>>().join(" ");
    let fams_html = util_picker(&all_fams, fam_filter, |f| util_link(win_word, Some(f), proj_filter));
    let projs_html = util_picker(&all_projs, proj_filter, |p| util_link(win_word, fam_filter, Some(p)));
    let _ = write!(
        out,
        r#"<p>Window: {picks} &middot; <a href="{}">all</a></p><details{}><summary>One family or one project</summary><p>Family: {fams_html}</p><p>Project: {projs_html}</p></details><div class="util-grid">"#,
        util_link(win_word, None, None), if fam_filter.or(proj_filter).is_some() { " open" } else { "" }
    );
    if covered_s + 60 < hours * 3600 {
        let cov = if covered_s < 7200 { format!("{} min", covered_s / 60) } else { format!("{:.1} h", covered_s as f64 / 3600.0) };
        let _ = write!(out, r#"<p class="sub">The samples cover the last {cov} of this window: the axis starts at the first one (the sample began when this release first ran).</p>"#);
    }
    let newest_txt = newest_age_s.map_or_else(|| "none yet".into(), |s| format!("{s} s ago"));
    let _ = write!(
        out,
        r#"<p class="sub util-key"><span class="a">&#9632; lanes available</span><span class="r">&#9644; lanes running</span><span class="u">&#9632; unknown (stale seat)</span><span class="w">&#9632; walled or unknown mode</span>{} samples in the window; newest {newest_txt}</p>"#,
        in_win.len()
    );
    if families.is_empty() {
        out.push_str("<p>No lane sample in this window yet: the bones clock writes one a minute (bones.lanecap.sample_s).</p>");
    }
    let mut idle_families: Vec<&FamSeries> = Vec::new();
    let active_count = families.iter().filter(|f| fam_filter.is_some() || f.ma > 0.0 || f.mr > 0.0).count();
    let chart_buckets = if fam_filter.is_some() { BUCKETS } else { (240 / active_count.max(1)).clamp(12, BUCKETS) };
    for f in &families {
        if fam_filter.is_none() && f.ma <= 0.0 && f.mr <= 0.0 {
            idle_families.push(f);
            continue;
        }
        let mode_s = f.mode.as_deref().map_or_else(String::new, |m| format!(" &middot; mode {}", esc(m)));
        let chart = if chart_buckets < f.pts.len() { util_chart(&downsample_pts(&f.pts, chart_buckets), hours) } else { util_chart(&f.pts, hours) };
        let _ = write!(
            out,
            "<div><h2>{} <small>mean {} of {} lanes running ({}){mode_s}</small></h2>{chart}</div>",
            esc(&f.fam), fmt_num(f.mr), fmt_num(f.ma), fmt_pct(f.pct)
        );
    }
    out.push_str("</div>");
    if !idle_families.is_empty() {
        let _ = write!(
            out,
            r#"<details><summary>{} idle families (0 of 0 lanes)</summary><table><tr><th>family</th><th>lanes</th><th>mode</th></tr>"#,
            idle_families.len()
        );
        for f in &idle_families {
            let mode_s = f.mode.as_deref().unwrap_or("-");
            let _ = write!(
                out,
                r#"<tr><td><a href="{}">{}</a></td><td>0 of 0</td><td>{}</td></tr>"#,
                util_link(win_word, Some(&f.fam), proj_filter), esc(&f.fam), esc(mode_s)
            );
        }
        out.push_str("</table></details>");
    }
    if !projects_util.is_empty() {
        out.push_str(r#"<h2>Projects <small>mean lanes running of available in the window, and utilization</small></h2><table><tr><th>project</th><th>running</th><th>available</th><th>utilization</th></tr>"#);
        for (p, r, a, u) in projects_util.iter().take(40) {
            let _ = write!(
                out, r#"<tr><td><a href="{}">{}</a></td><td>{}</td><td>{}</td><td>{}</td></tr>"#,
                util_link(win_word, fam_filter, Some(p)), esc(p), fmt_num(*r), fmt_num(*a), fmt_pct(*u)
            );
        }
        out.push_str("</table>");
    }
    if !seats_util.is_empty() {
        out.push_str(r#"<details><summary>Each seat <small>mean lanes running (its own turn and its helpers) of available, utilization, and peak</small></summary><table><tr><th>seat</th><th>project</th><th>family</th><th>running</th><th>available</th><th>utilization</th><th>peak</th></tr>"#);
        for s in seats_util.iter().take(60) {
            let _ = write!(
                out, r#"<tr><td>{}</td><td>{}</td><td><a href="{}">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>"#,
                esc(&s.seat), esc(&s.proj), util_link(win_word, Some(&s.fam), proj_filter), esc(&s.fam), fmt_num(s.mr), fmt_num(s.ma), fmt_pct(s.pct), fmt_num(s.peak)
            );
        }
        out.push_str("</table></details>");
    }
    out.push_str(r#"<p class="sub">Also: <a href="/capacity">Capacity</a> (each account pool, and each seat's cap and load now).</p></section>"#);
    out
}

fn parse_utilization_rows(raw: &[Value]) -> (Vec<SampleSnap>, f64, Option<u64>) {
    let wall = now_epoch();
    let max_at = raw.iter().filter_map(|r| r.get("at").and_then(Value::as_f64)).fold(None::<f64>, |a, b| Some(a.map_or(b, |x| x.max(b))));
    let (now, newest_age) = match max_at {
        Some(t) if (wall - t).abs() <= 7.0 * 86_400.0 => {
            let n = wall.max(t);
            (n, Some((n - t).max(0.0).round() as u64))
        }
        Some(t) => (t, Some(0)),
        None => (wall, (!raw.is_empty()).then_some(0)),
    };

    let mut snaps: Vec<SampleSnap> = Vec::new();
    let mut flat_idx: BTreeMap<i64, usize> = BTreeMap::new();
    for (idx, row) in raw.iter().enumerate() {
        let at = row.get("at").and_then(Value::as_f64)
            .unwrap_or_else(|| now - ((raw.len().saturating_sub(1 + idx)) as f64) * 60.0);
        if let Some(arr) = row.get("seats").and_then(Value::as_array) {
            let mut seats = Vec::new();
            for e in arr {
                let Some(a) = e.as_array() else { continue };
                if a.len() < 5 { continue; }
                let (running, available) = (a[3].as_f64().unwrap_or(0.0), a[4].as_f64().unwrap_or(0.0));
                seats.push(SeatObs {
                    seat: val_str(&a[0]), project: val_str(&a[1]), family: val_str(&a[2]),
                    running, available, peak: running,
                });
            }
            let unknown = row.get("unknown").and_then(Value::as_array).map(|a| {
                a.iter().filter_map(|u| {
                    let ua = u.as_array()?;
                    (ua.len() >= 3).then(|| (val_str(&ua[1]), val_str(&ua[2])))
                }).collect()
            }).unwrap_or_default();
            let mut modes = BTreeMap::new();
            if let Some(fams) = row.get("families").and_then(Value::as_object) {
                for (k, v) in fams {
                    let base = k.split('@').next().unwrap_or(k);
                    if let Some(m) = v.as_array().and_then(|a| a.first()).and_then(Value::as_str) {
                        modes.insert(base.to_owned(), m.to_owned());
                    }
                }
            }
            snaps.push(SampleSnap { at, seats, unknown, modes });
            continue;
        }

        // Flat per-seat sample row: merge rows that share an explicit `at` into one snapshot.
        let (running, available) = match (row.get("running").and_then(Value::as_f64), row.get("available").and_then(Value::as_f64)) {
            (Some(r), Some(a)) => (r, a),
            (Some(r), None) => (r, 100.0),
            (None, _) => {
                let u = row.get("utilization").or_else(|| row.get("pct")).and_then(|v| {
                    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim_end_matches('%').trim().parse::<f64>().ok()))
                }).unwrap_or(0.0);
                (u, 100.0)
            }
        };
        let seat = row.get("seat").map(val_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "seat".into());
        let project = row.get("project").map(val_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "unassigned".into());
        let family = row.get("family").map(val_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".into());
        let peak = row.get("peak").and_then(Value::as_f64).unwrap_or(running);
        let obs = SeatObs { seat, project: project.clone(), family: family.clone(), running, available, peak };
        let key = if row.get("at").is_some() { (at * 10.0).round() as i64 } else { -1 - idx as i64 };
        let snap = if let Some(&pos) = flat_idx.get(&key) {
            &mut snaps[pos]
        } else {
            flat_idx.insert(key, snaps.len());
            snaps.push(SampleSnap { at, seats: Vec::new(), unknown: Vec::new(), modes: BTreeMap::new() });
            snaps.last_mut().expect("pushed")
        };
        snap.seats.push(obs);
        if let Some(m) = row.get("mode").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            snap.modes.insert(family.clone(), m.to_owned());
        }
        if row.get("unknown").and_then(Value::as_u64).unwrap_or(0) > 0 {
            snap.unknown.push((project, family));
        }
    }
    snaps.sort_by(|a, b| a.at.total_cmp(&b.at));
    (snaps, now, newest_age)
}

fn fmt_svg(v: f64) -> String {
    let r = (v * 10.0).round() / 10.0;
    let r = if r == 0.0 { 0.0 } else { r };
    format!("{r:.1}").trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn downsample_pts(pts: &[Option<BucketPt>], target: usize) -> Vec<Option<BucketPt>> {
    let (n, target) = (pts.len(), target.max(1));
    (0..target).map(|i| {
        let (lo, hi) = (i * n / target, ((i + 1) * n / target).max(i * n / target + 1).min(n));
        let (mut r, mut a, mut u, mut t, mut c, mut mode) = (0.0, 0.0, 0.0, 0.0, 0usize, None::<String>);
        for p in pts[lo..hi].iter().flatten() {
            r += p.running; a += p.available; u += p.unknown; t += p.t; c += 1;
            if matches!(p.mode.as_deref(), Some("WALLED" | "UNKNOWN"))
                || (!matches!(mode.as_deref(), Some("WALLED" | "UNKNOWN")) && p.mode.is_some())
            {
                mode = p.mode.clone();
            }
        }
        (c > 0).then(|| BucketPt { t: t / c as f64, running: r / c as f64, available: a / c as f64, unknown: u / c as f64, mode })
    }).collect()
}

fn util_chart(points: &[Option<BucketPt>], hours: u64) -> String {
    let (width, height) = (600.0_f64, 110.0_f64);
    let top = points.iter().flatten().map(|p| p.available + p.unknown).fold(1.0_f64, f64::max);
    let bw = width / points.len().max(1) as f64;
    let bw_s = fmt_svg(bw);
    let y = |v: f64| height - v * (height - 6.0) / top;

    let (mut avail_runs, mut run_runs) = (Vec::<Vec<(f64, f64)>>::new(), Vec::<Vec<(f64, f64)>>::new());
    let (mut cur_a, mut cur_r) = (Vec::new(), Vec::new());
    let (mut unk, mut cells) = (String::new(), String::new());

    for (i, pt) in points.iter().enumerate() {
        let x = (i as f64 + 0.5) * bw;
        let Some(p) = pt else {
            if !cur_a.is_empty() { avail_runs.push(std::mem::take(&mut cur_a)); }
            if !cur_r.is_empty() { run_runs.push(std::mem::take(&mut cur_r)); }
            continue;
        };
        cur_a.push((x, y(p.available)));
        cur_r.push((x, y(p.running)));
        let bx = fmt_svg(i as f64 * bw);
        if p.unknown > 0.0 {
            let (yt, yb) = (y(p.available + p.unknown), y(p.available));
            let _ = write!(unk, r#"<rect class="unk" x="{bx}" y="{}" width="{bw_s}" height="{}"/>"#, fmt_svg(yt), fmt_svg((yb - yt).max(0.0)));
        }
        let shade = if matches!(p.mode.as_deref(), Some("WALLED" | "UNKNOWN")) { r#" class="walled""# } else { "" };
        let pct = if p.available > 0.0 { format!("{}%", (100.0 * p.running / p.available).round() as i64) } else { "-".into() };
        let unk_s = if p.unknown > 0.0 { format!("; {} stale", fmt_num(p.unknown)) } else { String::new() };
        let mode_s = p.mode.as_deref().map_or_else(String::new, |m| format!(" {m}"));
        let _ = write!(
            cells,
            r#"<rect{shade} x="{bx}" y="0" width="{bw_s}" height="110"><title>{} {}/{} ({pct}){unk_s}{mode_s}</title></rect>"#,
            fmt_utc_mdhm(p.t), fmt_num(p.running), fmt_num(p.available)
        );
    }
    if !cur_a.is_empty() { avail_runs.push(cur_a); }
    if !cur_r.is_empty() { run_runs.push(cur_r); }

    let mut area = String::new();
    for r in avail_runs {
        let pts_s = r.iter().map(|(px, py)| format!("{},{}", fmt_svg(*px), fmt_svg(*py))).collect::<Vec<_>>().join(" ");
        let _ = write!(area, r#"<polygon class="avail" points="{},110 {pts_s} {},110"/>"#, fmt_svg(r[0].0), fmt_svg(r[r.len() - 1].0));
    }
    let mut line = String::new();
    for r in run_runs {
        if r.len() > 1 {
            let pts_s = r.iter().map(|(px, py)| format!("{},{}", fmt_svg(*px), fmt_svg(*py))).collect::<Vec<_>>().join(" ");
            let _ = write!(line, r#"<polyline class="run" points="{pts_s}"/>"#);
        } else if r.len() == 1 {
            let (px, py) = r[0];
            let py_s = fmt_svg(py);
            let _ = write!(line, r#"<polyline class="run" points="{},{py_s} {},{py_s}"/>"#, fmt_svg((px - bw * 0.4).max(0.0)), fmt_svg((px + bw * 0.4).min(width)));
        }
    }
    format!(
        r#"<p class="sub">top of the chart: {} lanes</p><svg class="util" viewBox="0 0 600 110" width="100%" height="110" preserveAspectRatio="none" role="img" aria-label="lanes available and running over {hours} hours">{area}{unk}{line}<g class="cells">{cells}</g></svg>"#,
        fmt_num(top)
    )
}

fn util_link(h: &str, family: Option<&str>, project: Option<&str>) -> String {
    let mut parts = vec![format!("h={}", qenc(h))];
    if let Some(f) = family { parts.push(format!("family={}", qenc(f))); }
    if let Some(p) = project { parts.push(format!("project={}", qenc(p))); }
    format!("/utilization?{}", parts.join("&amp;"))
}

fn util_picker(items: &BTreeSet<String>, active: Option<&str>, href: impl Fn(&str) -> String) -> String {
    if items.is_empty() { return "-".into(); }
    items.iter().map(|v| {
        if active == Some(v.as_str()) { format!("<b>{}</b>", esc(v)) }
        else { format!(r#"<a href="{}">{}</a>"#, href(v), esc(v)) }
    }).collect::<Vec<_>>().join(" ")
}

// --- Formatting primitives ---

fn meta_pairs(pairs: &[(&str, Option<String>)]) -> String {
    pairs.iter().filter_map(|(k, v)| {
        let s = v.as_deref().filter(|s| !s.is_empty())?;
        Some(format!("{} <code>{}</code>", esc(k), esc(s)))
    }).collect::<Vec<_>>().join(" ")
}

fn pre_box(text: &str, cap: usize) -> String {
    let total = text.chars().count();
    if total <= cap {
        return format!("<pre>{}</pre>", esc(text));
    }
    let shown: String = text.chars().take(cap).collect();
    format!("<pre>{}\n[+{} characters not drawn here; ?format=json has them]</pre>", esc(&shown), total - cap)
}

fn size_str(n: u64) -> String {
    if n < 2048 { format!("{n} B") } else { format!("{:.1} KB", n as f64 / 1024.0) }
}

fn sensor_ago(now: f64, at: Option<f64>) -> String {
    let Some(t) = at else { return "never".into() };
    let s = (now - t).max(0.0) as u64;
    if s < 90 { format!("{s}s") } else if s < 5400 { format!("{}m", s / 60) }
    else if s < 172_800 { format!("{}h", s / 3600) } else { format!("{}d", s / 86_400) }
}

fn fmt_num(v: f64) -> String {
    let r = (v * 100.0).round() / 100.0;
    let r = if r == 0.0 { 0.0 } else { r };
    format!("{r:.2}").trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn fmt_pct(pct: Option<f64>) -> String {
    pct.map_or_else(|| "-".into(), |v| {
        let r = (v * 10.0).round() / 10.0;
        let r = if r == 0.0 { 0.0 } else { r };
        format!("{}%", format!("{r:.1}").trim_end_matches('0').trim_end_matches('.'))
    })
}

fn fmt_utc_mdhm(epoch: f64) -> String {
    let (_, mo, d, h, m) = utc_ymdhm(epoch.max(0.0) as i64);
    format!("{mo:02}-{d:02} {h:02}:{m:02}Z")
}

#[cfg(test)]
mod chart_size_tests {
    use super::*;

    fn one_family(n: usize) -> Vec<Option<BucketPt>> {
        (0..n).map(|i| Some(BucketPt {
            t: 1_797_000_000.0 + i as f64 * 60.0, running: 3.0, available: 10.0, unknown: 2.0,
            mode: Some("SIP".into()),
        })).collect()
    }

    /// The /utilization page was 144,483 bytes against a 131,072 bar. Most of it was the chart's per-sample hover text:
    /// one title per sample, the whole line spelled out, ~1,276 of them across 10 families at ~88 bytes each. So a
    /// title keeps only what a hover needs (time, running of available, the share, unknowns and mode; own turns +
    /// subagents is their sum and is dropped) and every sample still has its cell.
    #[test]
    fn a_sample_title_stays_short_and_every_sample_keeps_its_cell() {
        let pts = one_family(61);
        let html = util_chart(&pts, 1);
        assert_eq!(html.matches(r#"y="0" width="#).count(), 61, "every sample still has its cell");
        let titles: Vec<&str> = html.split("<title>").skip(1).map(|t| &t[..t.find("</title>").unwrap_or(0)]).collect();
        assert_eq!(titles.len(), 61);
        let longest = titles.iter().map(|t| t.len()).max().unwrap_or(0);
        assert!(longest <= 48, "the longest title is {longest} bytes: {}", titles.iter().max_by_key(|t| t.len()).unwrap_or(&""));
        let title_bytes: usize = titles.iter().map(|t| t.len()).sum();
        assert!(title_bytes <= 45 * 61, "title text is {title_bytes} bytes for 61 samples (was ~88 each)");
    }
}
