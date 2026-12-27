
use crate::backing::PageData;
use crate::pages_b2::{arr_field, bopt, fopt, kept_query, now_epoch, qenc, qopt, sopt, sv, uopt, val_str};
use crate::render::{ago_words, esc, shipped_js};
use crate::{look, navplan};
use serde_json::{Map, Value};
use std::fmt::Write;
use std::sync::LazyLock;

const DRAW_CAP: usize = 2000;
const NOTICE_CAP: usize = 1000;
const ITEM_TEXT_CAP: u64 = 24 * 1024;
const READING_FRESH_S: f64 = 60.0;

const HOOK_ORDER: &[&str] = &[
    "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "PostToolUseFailure", "Stop",
    "StopFailure", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd",
];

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
        if arg_seat.or(query_seat).is_some() { out.push_str(&picker_body(&Value::Object(data.facts.clone()), query)); }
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
        return format!(r#"<section class="panel" data-view="sensors"><h1>Seat sensors</h1>{}</section>"#, picker_body(doc, query));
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
fn picker_body(doc: &Value, query: &Map<String, Value>) -> String {
    // A tab asked for before there is a seat is carried to the seat that is picked.
    let asked = SENSORS_TABS.iter().skip(1).find(|(key, _)| query.get("tab").and_then(Value::as_str) == Some(*key));
    let tab = asked.map_or_else(String::new, |(key, _)| format!("?tab={key}"));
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
    let mut out = asked.map_or_else(|| "<p>Choose an agent to see its latest checks and limits.</p>".to_owned(), |(_, label)| format!(r#"<p>Choose an agent to see its {label}.</p>"#));
    out.push_str(r#"<p class="sub">Most recently fed:</p><div class="chips">"#);
    for (seat, _, _) in rows.iter().take(8) {
        let _ = write!(out, r#"<a class="pill" href="/sensors/{}{tab}">{}</a>"#, esc(&qenc(seat)), esc(seat));
    }
    out.push_str("</div>");
    let other = uopt(doc, "other_seats").unwrap_or(0);
    if other > 0 {
        let _ = write!(out, r#"<p class="sub">{} seats of other projects are not listed.</p>"#, other);
    }
    let _ = write!(out, r#"<form class="find" method="get" action="/sensors">{}<label for="sx-seat">Seat</label> <select name="seat" id="sx-seat">"#, asked.map_or_else(String::new, |(key, _)| format!(r#"<input type="hidden" name="tab" value="{key}">"#)));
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
    let technical = meta_pairs(&[
        ("session", b.and_then(|x| x.get("session")).map(val_str)),
        ("transcript", b.and_then(|x| x.get("transcript")).map(val_str)),
        ("read so far", feed.and_then(|x| size_of(x, "read_bytes"))),
    ]);
    let feedline = meta_pairs(&[("items held", feed.and_then(|x| x.get("items_held")).map(val_str))]);
    let said: Vec<&str> = [b.and_then(|x| x.get("why")).and_then(Value::as_str), feed.and_then(|x| x.get("why")).and_then(Value::as_str)]
        .into_iter().flatten().filter(|s| !s.is_empty()).collect();
    let under = if technical.is_empty() { String::new() } else { format!(r#"<details class="meta"><summary>Technical details</summary>{technical}</details>"#) };
    if feedline.is_empty() && said.is_empty() { return under; }
    let mut out = format!(r#"<p class="meta">{feedline}"#);
    if !said.is_empty() { let _ = write!(out, r#" <span class="why">{}</span>"#, esc(&said.join(" "))); }
    out.push_str("</p>");
    out + &under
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
        let sized = hooks.iter().any(|h| h.get("bytes").is_some());
        for h in hooks {
            let last = h.get("last_at").and_then(Value::as_f64);
            let _ = write!(
                rows,
                "<tr><td>{}</td><td>{}</td>{}<td>{}</td></tr>",
                esc(sv(h, "event")), uopt(h, "count").unwrap_or(0), if sized { format!("<td>{}</td>", size_of(h, "bytes").unwrap_or_default()) } else { String::new() },
                last.map_or_else(|| "-".into(), |t| format!("{} ago", ago_words((now - t).max(0.0) as u64)))
            );
        }
        let (head, column) = if sized { ("Bytes by hook", "<th>Bytes</th>") } else { ("Items by hook", "") };
        let _ = write!(out, r#"<h2>{head} <small>what each hook point put into the context, in the items held</small></h2><div class="scroll"><table class="cols"><tr><th>Hook</th><th>Items</th>{column}<th>Last</th></tr>"#);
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
        HOOK_ORDER.contains(&ev).then_some((ev, h.get("bytes").and_then(Value::as_u64)?))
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
        let size = size_after(it);
        let elided = it.get("elided").and_then(Value::as_u64).filter(|&n| n > 0)
            .map(|n| format!(", hook command elided ({})", size_str(n))).unwrap_or_default();
        let cut = if it.get("cut").and_then(Value::as_bool) == Some(true) {
            format!(", cut at {} when held", size_str(ITEM_TEXT_CAP))
        } else { String::new() };
        let text = it.get("text").and_then(Value::as_str).unwrap_or("");
        let _ = write!(body, r#"<div class="item{new_cls}"><p class="meta">{} {} ago{size}{elided}{cut}</p>{}"#,
            esc(name), sensor_ago(now, at), pre_box(text, DRAW_CAP));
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
    let meta = meta_pairs(&[
        ("body", h.get("producer").map(val_str)),
        ("held", Some(format!("{count}{}", size_after(h)))),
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
            format!(", carried by {}", esc(c.get("wake").and_then(Value::as_str).unwrap_or("")))
        };
        let size = size_after(c);
        let text = c.get("text").and_then(Value::as_str).unwrap_or("");
        let _ = write!(body, r#"<div class="item{new_cls}"><p class="meta">{} ago{via}{size}</p>{}</div>"#,
            sensor_ago(now, at), pre_box(text, DRAW_CAP));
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
        let size = size_after(i);
        let text = i.get("text").and_then(Value::as_str).unwrap_or("");
        let _ = write!(body, r#"<div class="item{new_cls}"><p class="meta">{}, {} ago{size}</p>{}</div>"#,
            esc(name), sensor_ago(now, at), pre_box(text, NOTICE_CAP));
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

fn size_of(v: &Value, key: &str) -> Option<String> { v.get(key).and_then(Value::as_u64).map(size_str) }

/// ", 1.2 KB" after a row's age; nothing where the count is withheld.
fn size_after(v: &Value) -> String { size_of(v, "bytes").map_or_else(String::new, |s| format!(", {s}")) }

fn sensor_ago(now: f64, at: Option<f64>) -> String {
    let Some(t) = at else { return "never".into() };
    let s = (now - t).max(0.0) as u64;
    if s < 90 { format!("{s}s") } else if s < 5400 { format!("{}m", s / 60) }
    else if s < 172_800 { format!("{}h", s / 3600) } else { format!("{}d", s / 86_400) }
}
