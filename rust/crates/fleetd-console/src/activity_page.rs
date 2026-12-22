//! THE SECTIONS ANSWER ONLY WHILE THEIR SOURCES READ. A source that does not read is UNKNOWN with its why, never an
//! empty chart and never a guess; a category a seat never worked in is 0, not "?".
//!
//! Colours live in one file, assets/console_look.css (the retired board's palette, light and dark); the chart names a
//! category's token (`--c-land`) and never a colour.

use crate::backing::{PageData, SourceReport};
use crate::look;
use crate::render::esc;
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::path::PathBuf;

pub const PATH: &str = "/activity";

pub static PAGE: crate::registry::Page = crate::registry::Page {
    key: "activity",
    path: PATH,
    title: "Progress board",
    group: "Experimental",
    state: "experimental",
    cli: "this page with ?format=json; the release board's host file names its sources, and the seat activity graph reads the chat store",
    reader: "console_board.read + activity_page.enrich",
    source: crate::registry::SourceKind::Activity,
    supports_stream: false,
    parts: &[],
};
/// Rows kept in JSON facts per table and seat share rows drawn inline; more seats read "…and N more".
pub(crate) const ROWS_MAX: usize = 24;
/// Waiting land-queue rows drawn inline on /progress and /activity (full queue reads ?format=json).
pub(crate) const QUEUE_ROWS_MAX: usize = 10;
/// Max characters for a commit subject cell in the inline land tables (full subject reads ?format=json).
const SUBJECT_MAX: usize = 100;
/// The reader refreshes the document on each read; a document whose own stamp is older than this reads stale,
/// never fresh (the stamp is the read's `at_epoch`, so this fires only when the reader itself ran long ago).
const STALE_S: f64 = 900.0;

pub fn enrich(board: &PageData, chat: Option<&crate::chat::ChatPage>) -> PageData {
    // The board's own facts stay as they are: the gates, the built queue and the rest of the reading are what the
    // one page draws (crate::console_board::draw). Only the seat activity document is added here, beside the land
    // queue's waiting rows the land table draws.
    let mut facts = board.facts.clone();
    let board_ok = board.state != "unknown";
    let board_why: String = board
        .sources
        .first()
        .and_then(|s| s.why.as_deref())
        .filter(|w| !w.is_empty())
        .unwrap_or("the release board's reading did not read")
        .to_owned();
    facts.insert("board".into(), json!({"ok": board_ok, "why": if board_ok { Value::Null } else { Value::String(board_why.clone()) }}));

    // What waits to land: the board's built queue, waiting tickets oldest first.
    let queue = board.facts.get("built").and_then(|b| b.get("queue"));
    let waiting: Vec<Value> = queue
        .and_then(|q| q.get("items"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|x| x.get("on_main").and_then(Value::as_bool) != Some(true))
                .take(ROWS_MAX)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let queue_why = queue
        .and_then(|q| q.get("why"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| (!board_ok).then(|| board_why.clone()));
    facts.insert("land_queue".into(), json!({
        "n": queue.and_then(|q| q.get("n")).cloned().unwrap_or(Value::Null),
        "waiting_n": queue.and_then(|q| q.get("waiting_n")).cloned().unwrap_or(Value::Null),
        "unproven_n": queue.and_then(|q| q.get("unproven_n")).cloned().unwrap_or(Value::Null),
        "driven_p0_n": queue.and_then(|q| q.get("driven_p0_n")).cloned().unwrap_or(Value::Null),
        "lines_added": queue.and_then(|q| q.get("lines_added")).cloned().unwrap_or(Value::Null),
        "lines_removed": queue.and_then(|q| q.get("lines_removed")).cloned().unwrap_or(Value::Null),
        "rows": waiting,
        "why": Value::from(queue_why),
    }));

    let (activity, activity_why, graph_path) = match chat {
        Some(chat) => {
            let path = fleetd_chat::activity::cache_path(chat.chat_dir());
            if board_ok {
                match chat.activity_doc() {
                    Ok(doc) => {
                        let mut a = doc.as_object().cloned().unwrap_or_default();
                        a.remove("why");
                        (Some(a), None, path)
                    }
                    Err(why) => (None, Some(why), path),
                }
            } else {
                (None, Some(board_why.clone()), path)
            }
        }
        None => (None, Some("the console has no chat page bound".to_owned()), PathBuf::from("<chat-store>")),
    };
    facts.insert(
        "activity".into(),
        json!({"ok": activity.is_some(), "doc": activity.map_or(Value::Null, Value::Object), "why": Value::from(activity_why.clone())}),
    );

    // activity reads only while the board reads, so a ready graph always means both sources read.
    let graph_source = match &activity_why {
        Some(why) => SourceReport::unknown("seat activity graph", &graph_path, true, why.clone()),
        None => SourceReport::ready("seat activity graph", &graph_path, true, 0),
    };
    // The board's own sources come first (the host file the reading read), then the seat activity graph's report.
    let mut sources = board.sources.clone();
    sources.push(graph_source);
    PageData { state: board.state.clone(), sources, facts }
}

/// A share fraction as a whole percent ("0.34" -> "34%"). A share too small to round to 1 says so instead of reading 0.
fn pct(share: f64) -> String {
    match (share * 100.0).round() as i64 {
        0 if share > 0.0 => "&lt;1%".into(),
        0 => "0".into(),
        n => format!("{n}%"),
    }
}

fn n_or_q(v: Option<&Value>) -> String {
    match v.and_then(Value::as_i64) {
        Some(n) => n.to_string(),
        None => "unread".into(),
    }
}

fn age_s(v: Option<&Value>) -> String {
    match v.and_then(Value::as_i64) {
        Some(s) if s >= 3600 => format!("{}h", s / 3600),
        Some(s) => format!("{}m", (s + 30) / 60),
        None => "unread".into(),
    }
}

/// The page's tabs in the order they are drawn: the word in the address (`?tab=<key>`; the first tab is the bare
/// address) and the word on the tab. The chart is first and is what the bare address shows.
pub const TABS: [(&str, &str); 7] = [
    ("chart", "Activity"),
    ("seats", "Seats"),
    ("queue", "Land queue"),
    ("landed", "Landed"),
    ("lanes", "Lanes"),
    ("gates", "Release gates"),
    ("readings", "Readings"),
];

/// True for the board under any of its three routes (/activity, /progress, the retired alias).
pub(crate) fn is_board(key: &str) -> bool {
    [PAGE.key, crate::console_board::PAGE.key, crate::console_board::ALIAS_PAGE.key].contains(&key)
}

/// The page under `route`, showing the tab its address names. The tabs keep the reader on the route he came by, except
/// that the retired alias hands over to the board's own name: a page's text never spells the alias.
pub fn draw(data: &PageData, route: &str, query: &serde_json::Map<String, Value>) -> String {
    let route = if route == crate::console_board::ALIAS_PATH { crate::console_board::PATH } else { route };
    let on = look::tab_on(&TABS, query);
    format!(
        "{}{}<p class=\"sub\"><a href=\"{}\">node history</a> · <a href=\"{}\">dropped sections</a></p>",
        look::tabs("Progress board", route, &TABS, on),
        look::sheet(on, &tab_html(data, on)),
        crate::node_history::PATH,
        crate::dropped_sections::PATH
    )
}

/// One tab's body.
fn tab_html(data: &PageData, tab: &str) -> String {
    let act = data.facts.get("activity").unwrap_or(&Value::Null);
    match tab {
        "seats" => activity_html(act, seats_table),
        "queue" => crate::console_board::queue_html(data),
        "landed" => landed_html(data),
        "lanes" => crate::console_board::lanes_html(data),
        "gates" => crate::console_board::gates_html(data),
        "readings" => crate::console_board::readings_html(data),
        _ => activity_html(act, chart_sheet),
    }
}

/// A section drawn from the activity document, or the document's why when it did not read.
fn activity_html(act: &Value, draw: impl Fn(&Value) -> String) -> String {
    if act.get("ok").and_then(Value::as_bool) == Some(true) {
        return draw(act.get("doc").unwrap_or(&Value::Null));
    }
    let why = act.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("the activity document did not read");
    format!("<h2>Seat activity</h2><p class=\"notice warn\">UNKNOWN: {}</p>", esc(why))
}

/// The first screen: the chart, then the legend with each category's share of all the seat time, then the footnote.
fn chart_sheet(doc: &Value) -> String {
    format!(
        "<h2>Seat activity <small>what each seat worked on, seats per 30-minute bucket, last 48 h</small></h2>{}{}{}",
        chart(doc),
        legend(doc),
        footnote(doc)
    )
}

/// The category's whole count over the window, when its column reads.
fn category_total(doc: &Value, key: &str) -> Option<i64> {
    let col = doc.get("stack")?.get(key)?.as_array()?;
    Some(col.iter().filter_map(Value::as_i64).sum())
}

fn legend(doc: &Value) -> String {
    let cats = categories(doc);
    let all: i64 = cats.iter().filter_map(|(key, _)| category_total(doc, key)).sum();
    let mut out = String::from("<p class=\"legend\">");
    for (key, label) in &cats {
        let share = match category_total(doc, key) {
            Some(n) if all > 0 => pct(n as f64 / all as f64),
            Some(_) => "0".into(),
            None => "unread".into(),
        };
        let _ = write!(out, "<span>{}{} <b>{share}</b></span>", look::swatch(color(key)), esc(label));
    }
    out.push_str("</p>");
    out
}

/// The document's categories as (key, drawn label), bottom of the stack first. The quiet label's own explanation is in
/// the footnote, so the legend says the one word.
fn categories(doc: &Value) -> Vec<(String, String)> {
    let text = |c: &Value, k: &str| c.get(k).and_then(Value::as_str).unwrap_or("unnamed").to_owned();
    doc.get("categories")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| {
            let label = clean_label(&text(c, "label"));
            (text(c, "key"), label.split(" (").next().unwrap_or_default().to_owned())
        })
        .collect()
}

fn clean_label(label: &str) -> String {
    let mut out = label.to_owned();
    for word in ["current ", "current"] {
        out = out.replace(word, if word.ends_with(' ') { "" } else { "port" });
    }
    out
}

/// The category's colour token; assets/console_look.css holds the colours, light and dark.
fn color(key: &str) -> &'static str {
    match key {
        "build" => "var(--c-build)",
        "regress" => "var(--c-regress)",
        "legacy" => "var(--c-legacy)",
        "land" => "var(--c-land)",
        "hub" => "var(--c-hub)",
        "review" => "var(--c-review)",
        "coord" => "var(--c-coord)",
        "quiet" => "var(--c-quiet)",
        _ => "var(--c-other)",
    }
}

/// The chart: one bar per 30-minute bucket, each stack the seats present in it by category.
fn chart(doc: &Value) -> String {
    let buckets: Vec<i64> = doc.get("buckets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    let series: Vec<look::Series> = categories(doc)
        .into_iter()
        .filter_map(|(key, label)| {
            let col = doc.get("stack")?.get(&key)?.as_array()?;
            let values: Vec<i64> = col.iter().map(|v| v.as_i64().unwrap_or(0)).collect();
            (values.len() == buckets.len()).then(|| look::Series { color: color(&key), label, values })
        })
        .collect();
    if buckets.is_empty() || series.is_empty() {
        return "<p class=\"notice warn\">UNKNOWN: the activity document carries no category stack</p>".into();
    }
    look::stacked_bars(&buckets, &series, "Stacked bars: seats per work category per 30-minute bucket")
}

/// The section's footnote: what a bucket's category means, the service senders left out, when the document was
/// generated — a stalled writer reads stale, never fresh — and the presence warnings it carries. These are the
/// notes activity.py writes beside its numbers, which the old board prints under its chart.
fn footnote(doc: &Value) -> String {
    let mut inner = String::from(
        "a seat's bucket takes the category its posts score highest; a present seat with no post reads quiet (idle, walled or silent)",
    );
    let senders = doc.pointer("/services/senders").and_then(Value::as_i64).unwrap_or(0);
    if senders > 0 {
        let posts = doc.pointer("/services/posts").and_then(Value::as_i64).unwrap_or(0);
        let _ = write!(inner, "; {senders} service senders and their {posts} posts are left out");
    }
    let mut stale = false;
    if let Some(at) = doc.get("at_epoch").and_then(Value::as_f64) {
        let zone = fleetd_infra::time::Zone::local();
        let when = crate::console_board::local_time(&zone, at.floor() as i64);
        let age = fleetd_infra::time::UtcTimestamp::now().map(|n| n.as_unix_f64() - at);
        stale = age.is_some_and(|s| s > STALE_S);
        let label = age.filter(|s| *s >= 0.0).map(fleetd_infra::time::age_hm).unwrap_or_else(|| "age unknown".into());
        let _ = write!(inner, "; generated {} ({label})", esc(&when));
    }
    if stale {
        inner.push_str(" <span class=\"pill warn\">stale</span>");
    }
    let mut out = format!("<p class=\"sub\">{inner}</p>");
    let warns: Vec<&str> = ["live_warning", "roster_warning"]
        .iter()
        .filter_map(|k| doc.get(k).and_then(Value::as_str))
        .filter(|w| !w.trim().is_empty())
        .collect();
    if !warns.is_empty() {
        out.push_str(&format!("<p class=\"notice warn\">{}</p>", esc(&warns.join(" · "))));
    }
    out
}

/// Per seat: how it spent the buckets it was present in, as one bar and as numbers. The producer leaves out a category
/// the seat never worked in, so a missing share is 0; a row with no share map at all is unread and says so.
fn seats_table(doc: &Value) -> String {
    let cats = categories(doc);
    let seats = doc.get("seats").and_then(Value::as_array).cloned().unwrap_or_default();
    let head = "<h2>Share per seat <small>how each seat spent the hours it was present, last 48 h</small></h2>";
    if seats.is_empty() {
        return format!("{head}<p class=\"sub\">No seat posted in the window.</p>{}", footnote(doc));
    }
    let heads: String = cats
        .iter()
        .map(|(key, label)| format!("<th class=\"num\" title=\"{}\">{}{}</th>", esc(label), look::swatch(color(key)), esc(key)))
        .collect();
    // An unread or expired census gives the producer an empty live set, not evidence of inactivity.
    let census_warned = doc.get("live_warning").and_then(Value::as_str).is_some_and(|w| !w.trim().is_empty());
    let hours_per_bucket = doc.get("bucket_s").and_then(Value::as_f64).unwrap_or(1800.0) / 3600.0;
    let mut body = String::new();
    for s in seats.iter().take(ROWS_MAX) {
        let marker = match s.get("live").and_then(Value::as_bool) {
            Some(true) => "",
            Some(false) if !census_warned => " <small>not live</small>",
            _ => " <small>liveness unknown</small>",
        };
        let hours = s.get("buckets_present").and_then(Value::as_f64).map_or_else(|| "unread".into(), |b| format!("{:.1}", b * hours_per_bucket));
        let (mut bar, mut cells) = (String::new(), String::new());
        match s.get("share").and_then(Value::as_object) {
            Some(share) => {
                for (key, _) in &cats {
                    let part = share.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                    if part > 0.0 {
                        let _ = write!(bar, "<i style=\"width:{:.1}%;background:{}\"></i>", part * 100.0, color(key));
                    }
                    let _ = write!(cells, "<td class=\"num{}\">{}</td>", if part > 0.0 { "" } else { " none" }, pct(part));
                }
            }
            None => {
                let _ = write!(cells, "<td colspan=\"{}\">unread: the document carries no share for this seat</td>", cats.len());
            }
        }
        let _ = write!(
            body,
            "<tr><td>{}{marker}</td><td class=\"num\">{}</td><td class=\"num\">{hours}</td><td><div class=\"sbar\">{bar}</div></td>{cells}</tr>",
            esc(s.get("seat").and_then(Value::as_str).unwrap_or("unnamed")),
            n_or_q(s.get("posts")),
        );
    }
    let more = seats.len().saturating_sub(ROWS_MAX);
    let tail = if more > 0 { format!("<p class=\"sub\">…and {more} more seats (the whole share table reads ?format=json).</p>") } else { String::new() };
    format!("{head}{}<table class=\"act\"><tr><th>Seat</th><th class=\"num\">Posts</th><th class=\"num\">Hours</th><th>Share</th>{heads}</tr>{body}</table>{tail}{}", legend(doc), footnote(doc))
}

/// Rows each land table draws; the facts may carry more (land.recent_lands ships 25, the runs tail more).
const LAND_ROWS_MAX: usize = 6;
const LAND_VERDICTS_MAX: usize = 5;

fn page_text(s: &str) -> String {
    crate::console_board::neutral_text(s)
}

/// A fact why/basis as one clipped, page-safe line ("" reads as unread).
fn short_why(v: Option<&Value>) -> String {
    let s = v.and_then(Value::as_str).unwrap_or("unread");
    let s = page_text(s);
    let s: String = s.chars().take(80).collect();
    esc(&s)
}

fn clip_str(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn clip_ellipsis(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut cut: String = head.chars().take(max_chars.saturating_sub(1)).collect();
        cut.push('…');
        cut
    } else {
        head
    }
}

fn counts_text(map: Option<&Value>) -> String {
    let mut v: Vec<(String, i64)> = map
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, n)| n.as_i64().map(|n| (k.clone(), n)))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if v.is_empty() {
        "none".into()
    } else {
        v.iter().map(|(k, n)| format!("{} {n}", esc(k))).collect::<Vec<_>>().join(", ")
    }
}

/// Seconds since an epoch as the page's age words ("2h", "45m"); "unread" when the fact carries none.
fn ago_s(epoch: Option<&Value>, now: f64) -> String {
    match epoch.and_then(Value::as_f64) {
        Some(e) if now > 0.0 => age_s(Some(&Value::from(((now - e).max(0.0)) as i64))),
        _ => "unread".into(),
    }
}

fn pipeline_strip(lq: &Value, now: f64) -> String {
    if lq.is_null() || lq.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        return String::new();
    }
    let q = lq.get("queue").cloned().unwrap_or(Value::Null);
    let queued = match q.get("n").and_then(Value::as_i64) {
        Some(n) => format!("{n} queued (median {}, oldest {})", age_s(q.get("median_age_s")), age_s(q.get("oldest_age_s"))),
        None => format!("queue unread ({})", short_why(q.get("why"))),
    };
    let lands = lq.get("lands").cloned().unwrap_or(Value::Null);
    let lands_s = match lands.get("n_1h").and_then(Value::as_i64) {
        Some(n1) => format!(
            "lands on main {n1} last hour, {} in 24 h, newest {} ago",
            n_or_q(lands.get("n_24h")),
            ago_s(lands.get("newest_epoch"), now)
        ),
        None => format!("lands on main unread ({})", short_why(lands.get("why"))),
    };
    let runs = lq.get("runs").cloned().unwrap_or(Value::Null);
    let runs_s = if runs.get("why").is_some() || runs.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        format!("driver verdicts unread ({})", short_why(runs.get("why")))
    } else {
        format!("driver verdicts 1 h: {} · 24 h: {}", counts_text(runs.get("h1")), counts_text(runs.get("h24")))
    };
    format!("<p class=\"sub\">land pipeline: {queued} · {lands_s} · {runs_s}</p>")
}

fn verdict_color(k: &str) -> &'static str {
    match k {
        "pushed" | "landed" | "green" => "var(--ok)",
        "conflict" => "var(--warn)",
        "red" => "var(--bad)",
        "error" => "var(--code)",
        "already" => "var(--mut)",
        _ => "var(--accent)",
    }
}

fn verdict_keys(counts: &Value) -> Vec<String> {
    const ORDER: [&str; 5] = ["pushed", "conflict", "red", "error", "already"];
    let obj = match counts.as_object() {
        Some(o) => o,
        None => return Vec::new(),
    };
    let mut keys: Vec<String> = ORDER
        .iter()
        .filter(|k| obj.get(**k).and_then(Value::as_i64).unwrap_or(0) > 0)
        .map(|k| (*k).to_owned())
        .collect();
    let mut extra: Vec<&String> = obj.keys().filter(|k| !ORDER.contains(&k.as_str())).collect();
    extra.sort();
    keys.extend(extra.into_iter().cloned());
    keys
}

/// The counts split as one CSS-less stacked bar (inline SVG, the page's own chart convention) plus
/// its legend. Empty when no verdict counted.
fn verdict_bar(counts: &Value) -> String {
    let keys = verdict_keys(counts);
    let total: i64 = keys.iter().filter_map(|k| counts.get(k).and_then(Value::as_i64)).sum();
    if total <= 0 {
        return String::new();
    }
    let (mut x, mut rects, mut legend) = (0.0f64, String::new(), String::new());
    for k in &keys {
        let n = counts.get(k).and_then(Value::as_i64).unwrap_or(0);
        if n <= 0 {
            continue;
        }
        let w = 100.0 * n as f64 / total as f64;
        let c = verdict_color(k);
        rects.push_str(&format!("<rect x=\"{x:.2}\" y=\"0\" width=\"{w:.2}\" height=\"8\" style=\"fill:{c}\"/>"));
        legend.push_str(&format!("<span><i style=\"background:{c}\"></i>{} {n}</span>", esc(k)));
        x += w;
    }
    format!("<svg class=\"vbar\" viewBox=\"0 0 100 8\" preserveAspectRatio=\"none\" aria-hidden=\"true\">{rects}</svg><p class=\"legend\">{legend}</p>")
}

fn verdict_pill(outcome: &str) -> &'static str {
    match outcome {
        "pushed" | "landed" | "green" => "ok",
        "conflict" => "warn",
        "red" | "error" => "bad",
        _ => "",
    }
}

fn driver_verdicts(vc: &Value, recent: Option<&Vec<Value>>) -> String {
    if vc.is_null() {
        return String::new();
    }
    if vc.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        return format!("<h3>Driver verdicts</h3><p class=\"sub\">unread: {}</p>", short_why(vc.get("why")));
    }
    let counts = vc.get("counts").cloned().unwrap_or(Value::Null);
    let mut out = format!(
        "<h3>Driver verdicts</h3><p class=\"sub\">{} of {} result files read</p>",
        n_or_q(vc.get("read")),
        n_or_q(vc.get("files"))
    );
    out.push_str(&verdict_bar(&counts));
    let recent_total = recent.map_or(0, Vec::len);
    let rows: Vec<&Value> = recent.map(|r| r.iter().take(LAND_VERDICTS_MAX).collect()).unwrap_or_default();
    if !rows.is_empty() {
        out.push_str("<div class=\"scroll\"><table><tr><th>When</th><th>Verdict</th><th>Tip</th><th>Lane</th></tr>");
        for r in &rows {
            let outcome = r.get("outcome").and_then(Value::as_str).unwrap_or("?");
            out.push_str(&format!(
                "<tr><td data-l=\"When\">{}</td><td data-l=\"Verdict\"><span class=\"pill {}\">{}</span></td><td data-l=\"Tip\"><code>{}</code></td><td data-l=\"Lane\">{}</td></tr>",
                esc(r.get("local").and_then(Value::as_str).unwrap_or("?")),
                verdict_pill(outcome),
                esc(outcome),
                esc(&clip_str(r.get("tip").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("?"), 12)),
                esc(&clip_str(r.get("lane").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("?"), 48)),
            ));
        }
        out.push_str("</table></div>");
        let more = recent_total.saturating_sub(rows.len());
        if more > 0 {
            out.push_str(&format!("<p class=\"sub\">…and {more} more verdicts (?format=json)</p>"));
        }
    }
    out
}

fn catchup_block(c: &Value) -> String {
    if c.is_null() {
        return String::new();
    }
    if c.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        return format!("<h3>Catch-up train</h3><p class=\"sub\">unread: {}</p>", short_why(c.get("why")));
    }
    let main = c.get("main").and_then(Value::as_str).map(|s| clip_str(s, 12)).unwrap_or_else(|| "?".into());
    let job = c.get("regen_job").and_then(Value::as_str).map(|s| clip_str(s, 48)).unwrap_or_else(|| "?".into());
    let trunc = if c.get("truncated").and_then(Value::as_bool) == Some(true) { " · truncated" } else { "" };
    let mut out = format!(
        "<h3>Catch-up train</h3><p class=\"sub\">queue rows {} · answered {} · build-skipped {}{trunc} · regen <code>{}</code> at main <code>{}</code></p>",
        n_or_q(c.get("queue_rows")),
        n_or_q(c.get("answered_rows")),
        n_or_q(c.get("build_skipped_rows")),
        esc(&job),
        esc(&main),
    );
    let by_text = counts_text(c.get("answered_by_verdict"));
    let by = c.get("answered_by_verdict").and_then(Value::as_object).is_some_and(|o| !o.is_empty());
    if by {
        out.push_str(&format!("<p class=\"sub\">answered by verdict: {by_text}</p>"));
    }
    out
}

fn recent_lands_block(rl: &Value) -> String {
    if rl.is_null() {
        return String::new();
    }
    if rl.get("n").and_then(Value::as_i64).is_none() {
        return format!("<h3>Recent lands to main</h3><p class=\"sub\">unread: {}</p>", short_why(rl.get("why")));
    }
    let items = rl.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return "<h3>Recent lands to main</h3><p class=\"sub\">none in this reading</p>".into();
    }
    let mut out = String::from("<h3>Recent lands to main</h3><div class=\"scroll\"><table><tr><th>When</th><th>Sha</th><th>What</th></tr>");
    for r in items.iter().take(LAND_ROWS_MAX) {
        out.push_str(&format!(
            "<tr><td data-l=\"When\">{}</td><td data-l=\"Sha\"><code>{}</code></td><td data-l=\"What\">{}</td></tr>",
            esc(r.get("committed_local").and_then(Value::as_str).unwrap_or("?")),
            esc(r.get("short").and_then(Value::as_str).unwrap_or("?")),
            esc(&clip_ellipsis(r.get("subject").and_then(Value::as_str).unwrap_or(""), SUBJECT_MAX)),
        ));
    }
    out.push_str("</table></div>");
    let more = items.len().saturating_sub(LAND_ROWS_MAX);
    if more > 0 {
        out.push_str(&format!("<p class=\"sub\">…and {more} more (<a href=\"/landed\">all lands</a>)</p>"));
    }
    out
}

/// What waits to land: the queued tips, oldest first, each with how long it waited, its priority and its receipt.
pub(crate) fn queue_table(queue: &Value) -> String {
    let rows = queue.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    if rows.is_empty() {
        format!(
            "<h2>What waits to land</h2><p class=\"sub\">{} waiting, {} unproven · {}</p>",
            n_or_q(queue.get("waiting_n")),
            n_or_q(queue.get("unproven_n")),
            esc(queue.get("why").and_then(Value::as_str).unwrap_or("nothing waits"))
        )
    } else {
        let mut body = String::new();
        let drawn = rows.len().min(QUEUE_ROWS_MAX);
        for r in rows.iter().take(QUEUE_ROWS_MAX) {
            let receipt = r.get("receipt").and_then(Value::as_str).unwrap_or("unproven");
            let cls = match receipt {
                "green" => "ok",
                "red" => "bad",
                _ => "warn",
            };
            // Priority: what the ticket's author submitted beside what scripts/land drives it at (a live
            // land.run.train_priority entry or land.run.author_p0 raises a submitted normal ticket to p0, and an
            // author's own p0 under land.run.author_p0=normal is driven normal). A ticket whose stored green pre-gate
            // base is behind main in units its change touches waits for a changed-base recheck.
            let submitted = r.get("priority_submitted").and_then(Value::as_str).unwrap_or("normal");
            let driven = r.get("priority_driven").and_then(Value::as_str).unwrap_or(submitted);
            let mut prio = if submitted == driven {
                submitted.to_owned()
            } else {
                format!("submitted {submitted} · driven {driven}")
            };
            if let Some(named) = r.get("priority_named_by").and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty()) {
                prio.push_str(&format!(" ({named})"));
            }
            if r.get("recheck").and_then(Value::as_bool) == Some(true) {
                prio.push_str(" · waits for a changed-base recheck");
                if let Some(units) = r.get("recheck_units").and_then(Value::as_array) {
                    let u: Vec<&str> = units.iter().filter_map(Value::as_str).collect();
                    if !u.is_empty() { prio.push_str(&format!(" [{}]", u.join(", "))); }
                }
            }
            body.push_str(&format!(
                "<tr><td data-l=\"Tip\"><code>{}</code></td><td data-l=\"Subject\">{}</td><td data-l=\"Waited\">{}</td><td data-l=\"Priority\">{}</td><td data-l=\"Receipt\"><span class=\"pill {cls}\">{}</span></td><td data-l=\"State\">{}</td></tr>",
                esc(r.get("short").and_then(Value::as_str).unwrap_or("?")),
                esc(&clip_ellipsis(r.get("subject").and_then(Value::as_str).unwrap_or(""), SUBJECT_MAX)),
                esc(&age_s(r.get("age_s"))),
                esc(&prio),
                esc(receipt),
                esc(r.get("state").and_then(Value::as_str).unwrap_or("?"))
            ));
        }
        let waiting_total = queue.get("waiting_n").and_then(Value::as_u64).map(|n| n as usize).unwrap_or(rows.len());
        let more = waiting_total.saturating_sub(drawn).max(rows.len().saturating_sub(drawn));
        let tail = if more > 0 {
            format!("<p class=\"sub\">…and {more} more waiting (the full queue reads ?format=json).</p>")
        } else {
            String::new()
        };
        format!(
            "<h2>What waits to land <small>{} waiting of {}, {} unproven, +{}/-{} lines; {} driven p0</small></h2><div class=\"scroll\"><table><tr><th>Tip</th><th>Subject</th><th>Waited</th><th>Priority</th><th>Receipt</th><th>State</th></tr>{body}</table></div>{tail}",
            n_or_q(queue.get("waiting_n")),
            n_or_q(queue.get("n")),
            n_or_q(queue.get("unproven_n")),
            queue.get("lines_added").and_then(Value::as_i64).unwrap_or(0),
            queue.get("lines_removed").and_then(Value::as_i64).unwrap_or(0),
            n_or_q(queue.get("driven_p0_n")),
        )
    }
}

pub(crate) fn landed_html(data: &PageData) -> String {
    let Some(land) = data.facts.get("land").filter(|l| l.is_object()) else {
        return "<h2>Landed</h2><p class=\"notice warn\">UNKNOWN: the board's reading carries no land facts</p>".into();
    };
    let now = data.facts.get("at_epoch").and_then(Value::as_f64).unwrap_or(0.0);
    let unread = Value::Null;
    let lq = land.get("queue").unwrap_or(&unread);
    format!(
        "<h2>Landed</h2>{}<div class=\"pair\"><div>{}</div><div>{}{}</div></div>",
        pipeline_strip(lq, now),
        recent_lands_block(land.get("recent_lands").unwrap_or(&unread)),
        driver_verdicts(land.get("verdict_counts").unwrap_or(&unread), lq.pointer("/runs/recent").and_then(Value::as_array)),
        catchup_block(land.get("catchup").unwrap_or(&unread)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn tab(data: &PageData, word: &str) -> String {
        draw(data, PATH, json!({"tab": word}).as_object().unwrap())
    }

    /// Every tab's body as the console draws it, in tab order.
    fn one_page(data: &PageData) -> String {
        TABS.iter().map(|(key, _)| tab_html(data, key)).collect()
    }

    /// A 48 h document at the live scale: nine categories, 97 half-hour buckets, ending at `end`.
    fn live_scale_doc(end: i64) -> Value {
        let keys = ["build", "regress", "legacy", "land", "hub", "review", "coord", "other", "quiet"];
        let buckets: Vec<i64> = (0..97).map(|i| end - (96 - i) * 1800).collect();
        let cats: Vec<Value> = keys.iter().map(|k| json!({"key": k, "label": format!("{k} work")})).collect();
        let stack: serde_json::Map<String, Value> = keys.iter().enumerate()
            .map(|(ci, k)| ((*k).to_owned(), (0..97).map(|bi| if (bi + ci) % 4 == 0 { 0 } else { (bi + ci) % 5 + 1 }).collect::<Value>()))
            .collect();
        json!({"buckets": buckets, "categories": cats, "stack": stack, "bucket_s": 1800})
    }

    #[test]
    fn the_chart_is_the_first_section_of_the_page() {
        let board = board_with_gates_and_queue();
        let mut data = enrich(&board, None);
        data.facts.insert("activity".into(), json!({"ok": true, "doc": activity_doc()}));
        let html = draw(&data, PATH, &serde_json::Map::new());
        let section = html.split("<section").nth(1).expect("a section");
        assert!(section.contains("class=\"stack-chart\"") && section.contains("<svg"), "the first section is the chart: {html}");
        let chart_at = html.find("stack-chart").unwrap();
        for later in ["<table", "class=\"legend\"", "class=\"sub\"", "class=\"notice"] {
            assert!(html.find(later).is_none_or(|at| at > chart_at), "{later} comes before the chart: {html}");
        }
        for other in ["Release gates</h2>", "What waits to land", "land keeps main green"] {
            assert!(!html.contains(other), "{other} is behind its tab, not under the chart: {html}");
        }
    }

    /// Each tab is a plain link with an address of its own, marks itself, and shows its own section only.
    #[test]
    fn every_tab_has_its_own_address_and_needs_no_script() {
        let mut data = enrich(&board_with_gates_and_queue(), None);
        data.facts.insert("activity".into(), json!({"ok": true, "doc": activity_doc()}));
        let mut bodies = std::collections::BTreeSet::new();
        for (key, label) in TABS {
            let html = tab(&data, key);
            let href = if key == "chart" { PATH.to_owned() } else { format!("{PATH}?tab={key}") };
            assert!(html.contains(&format!("aria-current=\"page\" href=\"{href}\">{label}</a>")), "{key} marks its own link: {html}");
            assert_eq!(html.matches("aria-current").count(), 1, "one tab is on: {html}");
            assert_eq!(html.matches("<section").count(), 1, "{key} draws one section: {html}");
            assert!(!html.contains("<script") && !html.contains("onclick"), "{key} needs no script: {html}");
            bodies.insert(tab_html(&data, key));
        }
        assert_eq!(bodies.len(), TABS.len(), "no two tabs draw the same body");
        assert_eq!(tab(&data, "no-such-tab"), draw(&data, PATH, &serde_json::Map::new()), "an unknown tab shows the chart");
    }

    /// A category the seat never worked in is 0; a row the document carries no share for says it is unread. Never "?".
    #[test]
    fn a_missing_share_is_zero_and_an_unread_one_says_why() {
        let mut doc = activity_doc();
        doc["seats"] = json!([
            {"seat": "seat-a", "buckets_present": 6, "posts": 10, "live": true, "share": {"land": 0.996, "coord": 0.004}},
            {"seat": "seat-b", "posts": 1, "live": true}
        ]);
        doc["categories"].as_array_mut().unwrap().push(json!({"key": "coord", "label": "coordination"}));
        let html = seats_table(&doc);
        assert!(html.contains("<td class=\"num none\">0</td>"), "quiet is 0 for seat-a: {html}");
        assert!(html.contains("&lt;1%"), "a small share is not 0: {html}");
        assert!(html.contains("unread: the document carries no share"), "{html}");
        assert!(!html.contains("?</td>") && !html.contains(">?<"), "{html}");
    }

    fn board_with_gates_and_queue() -> PageData {
        let facts = json!({
            "gates": {"rows": [
                {"gate": 5, "name": "land keeps main green", "verdict": "GREEN", "a_lanes_left": 0},
                {"gate": 8, "name": "console walk", "verdict": "RED", "a_lanes_left": 3}
            ]},
            "built": {"queue": {
                "n": 2, "waiting_n": 1, "unproven_n": 1, "lines_added": 40, "lines_removed": 5,
                "items": [
                    {"ticket": "t1", "short": "abc123def456", "subject": "a tip waiting", "age_s": 3700, "state": "queued", "receipt": "unproven", "on_main": false},
                    {"ticket": "t2", "short": "fff999", "subject": "already on main", "age_s": 10, "state": "queued", "receipt": "green", "on_main": true}
                ]
            }}
        });
        PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() }
    }

    fn activity_doc() -> Value {
        json!({
            "schema": "activity/1",
            "at": "2026-12-16T20:00:00Z",
            "bucket_s": 1800, "window_s": 172800,
            "buckets": [1000, 2000, 3000, 4000, 5000, 6000],
            "categories": [
                {"key": "land", "label": "landing & release"},
                {"key": "quiet", "label": "quiet"}
            ],
            "stack": {"land": [2, 3, 1, 0, 2, 3], "quiet": [1, 0, 2, 3, 1, 0]},
            "grid": {},
            "seats": [
                {"seat": "seat-a", "buckets_present": 6, "posts": 10, "live": true,
                 "share": {"land": 0.5, "quiet": 0.5}}
            ],
            "services": {"senders": 3, "posts": 7},
            "source": "/dev/shm/fleet-chat"
        })
    }

    fn chat_page(tag: &str) -> (crate::chat::ChatPage, PathBuf) {
        let root = std::env::temp_dir().join(format!("act-page-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(chat_dir.join(".roster.json"), r#"{"seat-a": {"attendance": {}}, "seat-b": {"attendance": {}}}"#).unwrap();
        let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
        let row = |from: &str, id: &str, text: &str| {
            format!("{}\n", json!({"from": from, "id": id, "text": text, "ts": ts}))
        };
        std::fs::write(chat_dir.join("ops.jsonl"),
            row("seat-a", "a1", "the train landed on main")
                + &row("seat-b", "b1", "hello there, dispatch the next seat")).unwrap();
        (crate::chat::ChatPage::new(&chat_dir, &root), root)
    }

    #[test]
    fn the_queue_heading_shows_the_total_and_driven_p0_from_the_board() {
        let mut board = board_with_gates_and_queue();
        {
            let queue = board.facts.get_mut("built").and_then(|b| b.get_mut("queue")).and_then(Value::as_object_mut).unwrap();
            queue.insert("driven_p0_n".into(), json!(1));
            queue.insert("n".into(), json!(2));
            queue.insert("waiting_n".into(), json!(1));
        }
        let data = enrich(&board, None);
        let html = one_page(&data);
        assert!(html.contains("1 waiting of 2, 1 unproven"), "the queue total must read from the board: {html}");
        assert!(html.contains("; 1 driven p0<"), "the driver-effective p0 count must be a number, never ?: {html}");
    }

    #[test]
    fn queue_heading_renders_null_or_non_numeric_driven_p0_as_unread_never_raw() {
        for bad in [Value::Null, json!("<img src=x onerror=alert(1)>")] {
            let mut board = board_with_gates_and_queue();
            board.facts.get_mut("built").and_then(|b| b.get_mut("queue")).and_then(Value::as_object_mut).unwrap()
                .insert("driven_p0_n".into(), bad);
            let data = enrich(&board, None);
            let html = crate::console_board::queue_html(&data);
            assert!(html.contains("; unread driven p0<"), "non-numeric driven_p0_n must read unread: {html}");
            assert!(!html.contains("null driven p0") && !html.contains("<img"), "raw value leaked: {html}");
        }
    }

    #[test]
    fn the_word_current_is_not_on_the_page() {
        let (chat, root) = chat_page("word");
        let board = board_with_gates_and_queue();
        let data = enrich(&board, Some(&chat));
        let html = one_page(&data);
        assert!(!html.to_ascii_lowercase().contains("current"), "the word current must not be on the page: {html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gates_the_graph_and_what_waits_draw_together() {
        let (chat, root) = chat_page("draw");
        let board = board_with_gates_and_queue();
        let data = enrich(&board, Some(&chat));
        assert_eq!(data.state, "ok");
        // The one page: the gates ONCE (the board's own reading), the graph, and what waits to land.
        let html = one_page(&data);
        assert_eq!(html.matches("land keeps main green").count(), 1, "the gates draw once: {html}");
        // The activity graph: the legend, the SVG chart and the per-seat share table (each fixture seat's one
        // present bucket reads its whole share, 100%).
        assert!(html.contains("landing &amp; release"), "{html}");
        assert!(html.contains("<svg"), "{html}");
        assert!(html.contains("seat-a") && html.contains("100%"), "{html}");
        assert!(html.contains("30-minute bucket") && html.contains("48 h"), "{html}");
        // What waits to land: the waiting tip only, not the one already on main.
        assert!(html.contains("abc123def456") && html.contains("a tip waiting"), "{html}");
        assert!(!html.contains("already on main"), "{html}");
        // Links to node history.
        assert!(tab(&data, "chart").contains(crate::node_history::PATH), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_chat_page_or_board_is_unknown_never_empty() {
        let board = board_with_gates_and_queue();
        // No chat page bound: the seat activity graph reads UNKNOWN with its why; the board's own reading still reads.
        let missing = enrich(&board, None);
        let graph = missing.sources.iter().find(|s| s.name == "seat activity graph");
        assert!(graph.is_some_and(|s| s.state == "unknown"), "the activity graph source must read unknown: {:?}", missing.sources);
        let html = one_page(&missing);
        assert!(html.contains("UNKNOWN") && html.contains("no chat page bound"), "{html}");
        // A board that did not read: the sections read UNKNOWN with the board's why, and the graph's source report
        // carries it too.
        let (chat, root) = chat_page("badboard");
        let bad = PageData::unknown(SourceReport::unknown("release board", Path::new("<current>"), true, "board file missing"));
        let data = enrich(&bad, Some(&chat));
        let graph = data.sources.iter().find(|s| s.name == "seat activity graph");
        assert!(graph.is_some_and(|s| s.why.as_deref() == Some("board file missing")), "{:?}", data.sources);
        let html = one_page(&data);
        assert!(html.contains("UNKNOWN") && html.contains("board file missing"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_activity_graph_reads_the_chat_store_not_the_journal_file() {
        let board = board_with_gates_and_queue();
        // The journal carries a DECOY activity.json: a valid activity/1 document, but not the source
        // the graph may draw. enrich() takes no journal at all now, so nothing here can reach it.
        let journal = std::env::temp_dir().join(format!("act-chat-src-{}-j", std::process::id()));
        let _ = std::fs::remove_dir_all(&journal);
        std::fs::create_dir_all(&journal).unwrap();
        std::fs::write(journal.join("activity.json"), serde_json::to_vec(&json!({
            "schema": "activity/1",
            "seats": [{"seat": "python-writer", "buckets_present": 1, "posts": 1, "live": true, "share": {}}]
        })).unwrap()).unwrap();
        // The chat store the console's ChatPage is bound to: two roster seats, each with a recent post.
        let root = std::env::temp_dir().join(format!("act-chat-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(chat_dir.join(".roster.json"), r#"{"seat-a": {"attendance": {}}, "seat-b": {"attendance": {}}}"#).unwrap();
        let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
        let row = |from: &str, id: &str, text: &str| {
            format!("{}\n", json!({"from": from, "id": id, "text": text, "ts": ts}))
        };
        std::fs::write(chat_dir.join("ops.jsonl"),
            row("seat-a", "a1", "the rust port, cargo test, parity check")
                + &row("seat-b", "b1", "hello there, dispatch the next seat")).unwrap();
        let chat = crate::chat::ChatPage::new(&chat_dir, &root);
        let data = enrich(&board, Some(&chat));
        let act = data.facts.get("activity").cloned().unwrap_or(Value::Null);
        assert_eq!(act.get("ok").and_then(Value::as_bool), Some(true),
            "the graph draws from the chat store, not the journal's file: {:?}", act.get("why"));
        let doc = act.get("doc").cloned().unwrap_or(Value::Null);
        let seats = doc.get("seats").and_then(Value::as_array).cloned().unwrap_or_default();
        let names: Vec<&str> = seats.iter().filter_map(|s| s.get("seat").and_then(Value::as_str)).collect();
        assert!(names.contains(&"seat-a") && names.contains(&"seat-b"), "the chat store's seats draw: {names:?}");
        assert!(!names.contains(&"python-writer"), "the journal's decoy document is not the source: {names:?}");
        assert_eq!(doc.get("source").and_then(Value::as_str), Some(chat_dir.to_string_lossy().as_ref()),
            "the document names the chat store as its source: {doc}");
        let html = one_page(&data);
        assert!(html.contains("seat-a") && html.contains("<svg"), "{html}");
        let _ = std::fs::remove_dir_all(&journal);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_footnote_says_when_the_graph_was_generated_and_names_its_warnings() {
        let mut doc = activity_doc();
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        doc["at_epoch"] = json!(now - 30.0);
        doc["services"] = json!({"senders": 4, "posts": 40});
        doc["live_warning"] = json!("roster census not used: last written 45 min ago");
        let html = activity_html(&json!({"ok": true, "doc": doc}), seats_table);
        assert!(html.contains("generated"), "{html}");
        assert!(html.contains("4 service senders"), "{html}");
        assert!(html.contains("roster census not used"), "{html}");
        assert!(!html.contains("pill warn\">stale"), "a 30 s old document is not stale: {html}");
    }

    #[test]
    fn unread_census_is_unknown_not_evidence_that_a_seat_is_not_live() {
        let mut doc = activity_doc();
        doc["at_epoch"] = json!(fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64());
        doc["roster_warning"] = Value::Null;
        doc["live_warning"] = json!("roster census unread");
        // fleetd-chat::activity::live_seats returns an empty set when the census cannot be read.
        doc["seats"][0]["live"] = json!(false);
        let html = activity_html(&json!({"ok": true, "doc": doc}), seats_table);
        assert!(html.contains("roster census unread"), "{html}");
        assert!(!html.contains("not live"), "{html}");
        assert!(html.contains("liveness unknown"), "{html}");
    }

    #[test]
    fn a_stale_document_is_marked_and_a_seat_not_live_says_so() {
        let mut doc = activity_doc();
        doc["at_epoch"] = json!(1_600_000_000.0); // 2020: far past any refresh cadence
        doc["seats"].as_array_mut().unwrap().push(
            json!({"seat": "seat-b", "buckets_present": 3, "posts": 2, "live": false, "share": {"land": 1.0}}),
        );
        let html = activity_html(&json!({"ok": true, "doc": doc}), seats_table);
        assert!(html.contains("pill warn\">stale"), "a document this old must read stale: {html}");
        assert!(html.contains("seat-b") && html.contains("not live"), "{html}");
    }

    #[test]
    fn chart_uses_compact_stroked_bars_and_grouped_axes_at_live_scale() {
        let html = chart(&live_scale_doc(1_797_919_200));
        let svg = &html[html.find("<svg").unwrap()..html.find("</svg>").unwrap()];
        assert!(!svg.contains("<text"), "text in a stretched SVG is squeezed at 390 px: {svg}");
        assert_eq!(svg.matches("<path style=").count(), 9, "one path per category: {svg}");
        assert_eq!(svg.matches("<title>").count(), 97, "every bar says what it holds: {svg}");
        assert!(!svg.contains('#'), "a colour outside console_look.css: {svg}");
        assert!(html.len() < 28_000, "97 buckets of 9 categories: {} B", html.len());
    }

    fn board_with_land_facts() -> PageData {
        let facts = json!({
            "at_epoch": 1_800_000_000i64,
            "built": {"queue": {
                "n": 1, "waiting_n": 1, "unproven_n": 0, "lines_added": 10, "lines_removed": 2, "driven_p0_n": 0,
                "items": [
                    {"ticket": "t1", "short": "abc123def456", "subject": "a waiting tip", "age_s": 3700, "state": "queued", "receipt": "green", "on_main": false}
                ]
            }},
            "land": {
                "queue": {
                    "queue": {"n": 3, "with_time": 3, "median_age_s": 7200, "oldest_age_s": 20000, "basis": "b"},
                    "lands": {"n_1h": 2, "n_24h": 9, "newest_epoch": 1_799_999_400i64, "basis": "b"},
                    "runs": {"window_s": 86400, "h1": {"pushed": 2}, "h24": {"pushed": 8, "red": 1},
                        "recent": [
                            {"ts_epoch": 1_799_999_500i64, "local": "12-20 1:00PM UTC", "outcome": "pushed", "tip": "abcdef1234567890", "lane": "lane/x"},
                            {"ts_epoch": 1_799_999_000i64, "local": "12-20 12:00PM UTC", "outcome": "red", "tip": "fff999000111", "lane": "lane/y"}
                        ],
                        "basis": "b"}
                },
                "verdict_counts": {"files": 10, "read": 10, "counts": {"pushed": 3, "red": 1, "conflict": 1}, "basis": "b"},
                "catchup": {"queue_rows": 49, "truncated": false, "answered_rows": 154,
                    "answered_by_verdict": {"pushed": 100, "red": 54}, "answered_unparsed": 0,
                    "build_skipped_rows": 3, "main": "0123456789abcdef0123456789abcdef01234567",
                    "regen_job": "job_cu1", "basis": "b"},
                "recent_lands": {"n": 2, "basis": "b", "items": [
                    {"sha": "aaa", "short": "aaa111bbb222", "subject": "first land subject", "committed_epoch": 1, "committed_local": "12-20 1:00PM UTC"},
                    {"sha": "bbb", "short": "ccc333ddd444", "subject": "second land subject", "committed_epoch": 2, "committed_local": "12-20 12:00PM UTC"}
                ]}
            }
        });
        PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() }
    }

    #[test]
    fn the_land_section_shows_pipeline_verdicts_catchup_and_recent_lands() {
        let html = one_page(&board_with_land_facts());
        // The livestrip: queued with median and oldest age, lands per hour/day, driver verdicts per window.
        assert!(html.contains("land pipeline:"), "{html}");
        assert!(html.contains("3 queued (median 2h, oldest 5h)"), "{html}");
        assert!(html.contains("lands on main 2 last hour, 9 in 24 h"), "{html}");
        assert!(html.contains("driver verdicts 1 h: pushed 2 · 24 h: pushed 8, red 1"), "{html}");
        // The train-verdicts split: counts, the bar and its legend, then the newest verdict rows.
        assert!(html.contains("Driver verdicts"), "{html}");
        assert!(html.contains("10 of 10 result files read"), "{html}");
        assert!(html.contains("class=\"vbar\""), "{html}");
        assert!(html.contains("pushed 3") && html.contains("conflict 1") && html.contains("red 1"), "{html}");
        assert!(html.contains("12-20 1:00PM UTC") && html.contains("abcdef123456") && html.contains("lane/x"), "{html}");
        assert!(html.contains("12-20 12:00PM UTC") && html.contains("fff999000111") && html.contains("lane/y"), "{html}");
        // The catch-up train's TSV counters and the recent lands table.
        assert!(html.contains("Catch-up train"), "{html}");
        assert!(html.contains("queue rows 49") && html.contains("answered 154") && html.contains("build-skipped 3"), "{html}");
        assert!(html.contains("job_cu1") && html.contains("0123456789ab"), "{html}");
        assert!(html.contains("answered by verdict: pushed 100, red 54"), "{html}");
        assert!(html.contains("Recent lands to main"), "{html}");
        assert!(html.contains("first land subject") && html.contains("aaa111bbb222"), "{html}");
        assert!(html.contains("second land subject") && html.contains("ccc333ddd444"), "{html}");
    }

    #[test]
    fn the_land_section_degrades_when_its_facts_are_absent_or_unread() {
        // No /land facts at all: the queue table still draws, none of the pipeline blocks appear.
        let bare = board_with_gates_and_queue();
        let html = one_page(&bare);
        assert!(html.contains("What waits to land"), "{html}");
        assert!(!html.contains("land pipeline:") && !html.contains("Driver verdicts")
            && !html.contains("Catch-up train") && !html.contains("Recent lands to main"), "{html}");
        // An unread land object: each block says unread in one line, never an empty guess. The whys
        // name state-dir paths carrying the migration word; the page must neutralize them.
        let w = crate::console_board::migration_word();
        let mut facts = bare.facts.clone();
        facts.insert("land".into(), json!({
            "queue": {"state": "UNKNOWN", "why": format!("tickets dir unread: /state/{w}-land/tickets: gone")},
            "verdict_counts": {"state": "UNKNOWN", "why": format!("land results unread: /state/{w}-land/results: gone")},
            "catchup": {"state": "UNKNOWN", "why": format!("/state/{w}-catchup/queue.tsv: gone")},
            "recent_lands": {"n": null, "why": "git log failed"}
        }));
        let data = PageData { state: "ok".into(), sources: Vec::new(), facts };
        let html = one_page(&data);
        assert!(html.contains("Driver verdicts") && html.contains("unread:"), "{html}");
        assert!(html.contains("Catch-up train") && html.contains("unread:"), "{html}");
        assert!(html.contains("Recent lands to main") && html.contains("unread:"), "{html}");
        // The migration word never reaches the page through a state-dir why.
        let word = ["ge", "n5"].concat();
        assert!(!html.contains(&word), "{html}");
    }

    #[test]
    fn one_page_bounds_full_live_board_land_pipeline_and_activity_html() {
        let bucket_end = 1_797_717_600i64;
        let buckets: Vec<i64> = (0..96).map(|i| bucket_end - (95 - i) * 1800).collect();
        let cats: Vec<Value> = (0..9)
            .map(|i| json!({"key": format!("c{i}"), "label": format!("category {i}")}))
            .collect();
        let mut stack = serde_json::Map::new();
        for ci in 0..9 {
            let vals: Vec<i64> = (0..96)
                .map(|bi| if (bi + ci) % 4 == 0 { 0 } else { ((bi + ci) % 5 + 1) as i64 })
                .collect();
            stack.insert(format!("c{ci}"), Value::from(vals));
        }
        let seats: Vec<Value> = (0..28)
            .map(|i| {
                json!({
                    "seat": format!("worker-seat-{i:02}"),
                    "buckets_present": 80,
                    "posts": 400 - i * 10,
                    "live": true,
                    "share": {"c0": 0.4, "c1": 0.2, "c2": 0.2, "c3": 0.2}
                })
            })
            .collect();
        let items: Vec<Value> = (0..24)
            .map(|i| {
                json!({
                    "ticket": format!("t{i}"),
                    "short": format!("{i:012x}"),
                    "subject": format!("land perf(console): long commit subject number {i:02} {}", "x".repeat(120)),
                    "age_s": 3600 + i * 60,
                    "state": "queued",
                    "receipt": "unproven",
                    "priority_submitted": "normal",
                    "priority_driven": if i == 0 { "p0" } else { "normal" },
                    "on_main": false
                })
            })
            .collect();
        let recent_verdicts: Vec<Value> = (0..12)
            .map(|i| {
                json!({
                    "ts_epoch": 1_799_999_500i64 - i * 60,
                    "local": "12-20 7:11PM PST",
                    "outcome": if i % 2 == 0 { "pushed" } else { "red" },
                    "tip": format!("{:012x}", i + 100),
                    "lane": format!("lane/worker-land-slice-{i:02}")
                })
            })
            .collect();
        let recent_lands: Vec<Value> = (0..25)
            .map(|i| {
                json!({
                    "sha": format!("{i:040x}"),
                    "short": format!("{i:012x}"),
                    "subject": format!("land fix(console): recent land number {i:02} {}", "y".repeat(110)),
                    "committed_epoch": 1_799_999_000i64 - i * 120,
                    "committed_local": "12-20 6:49PM PST"
                })
            })
            .collect();
        let gates: Vec<Value> = (1..=8)
            .map(|g| {
                json!({
                    "gate": g,
                    "name": format!("gate {g}"),
                    "verdict": "FAIL",
                    "summary": if g == 8 { format!("1 of 4 legs meet their bar; missed: {}", "z".repeat(860)) } else { "3 of 4 legs meet their bar".into() },
                    "owner": "owner-a",
                    "a_lanes_left": 100
                })
            })
            .collect();
        let facts = json!({
            "at": "2026-12-21T03:15:00Z",
            "at_epoch": 1_800_000_000i64,
            "seat_culture": {"verdict": "FAIL", "summary": format!("21 live seats of 157: 16 with a red badge. RED: {}", "r".repeat(900))},
            "gates": {"rows": gates},
            "built": {"queue": {
                "n": 24, "waiting_n": 24, "unproven_n": 24, "lines_added": 8495, "lines_removed": 702, "driven_p0_n": 1,
                "items": items
            }},
            "land": {
                "queue": {
                    "queue": {"n": 24, "with_time": 24, "median_age_s": 1800, "oldest_age_s": 5400},
                    "lands": {"n_1h": 10, "n_24h": 240, "newest_epoch": 1_799_999_400i64},
                    "runs": {"window_s": 86400, "h1": {"pushed": 10}, "h24": {"pushed": 150, "red": 20}, "recent": recent_verdicts}
                },
                "verdict_counts": {"files": 715, "read": 400, "counts": {"pushed": 154, "conflict": 144, "red": 77, "error": 3, "already": 14, "withdrawn": 8}},
                "catchup": {"queue_rows": 49, "truncated": false, "answered_rows": 154, "answered_by_verdict": {"pushed": 59, "conflict": 51, "red": 32, "already": 12}, "build_skipped_rows": 3, "main": "faae8aff714f", "regen_job": "job_f5e82bb2123fb7b6a55f1f99"},
                "recent_lands": {"n": 25, "items": recent_lands}
            },
            "activity": {"ok": true, "doc": {"buckets": buckets, "categories": cats, "stack": stack, "seats": seats}}
        });
        let data = PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() };
        let html = one_page(&data);
        // Every tab's <main> body leaves room for the ~32 KiB shared console shell under 65,536 B.
        for (key, _) in TABS {
            let body = tab(&data, key);
            assert!(body.len() < 27_000, "full live {key} body too heavy: {} B", body.len());
        }
        assert!(html.contains("submitted normal · driven p0"), "overridden priority must spell both submitted and driven");
        assert!(!html.contains("submitted normal · driven normal"), "matching priority stays concise");
        assert!(html.contains("…and 14 more waiting"), "waiting queue tail must report omitted rows: {html}");
        assert!(html.contains("…and 7 more verdicts"), "driver verdicts tail must report omitted rows: {html}");
        assert!(html.contains("…and 19 more (<a href=\"/landed\">all lands</a>)"), "recent lands tail must link to /landed: {html}");
        assert!(html.contains("…and 4 more seats"), "seats share tail must report omitted rows: {html}");
        assert!(!html.contains(&"z".repeat(300)), "gate Why HTML cell must be bounded");
        assert!(!html.contains(&"r".repeat(300)), "seat culture HTML row must be bounded");
    }
}