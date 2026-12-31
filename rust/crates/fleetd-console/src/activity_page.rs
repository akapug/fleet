//! THE SECTIONS ANSWER ONLY WHILE THEIR SOURCES READ. A source that does not read is "Not read" with its why, never an
//! empty chart and never a guess; a category a seat never worked in is 0, not "?".
//!
//! Colours live in one file, assets/console_charts.css; the chart names a category's token (`--c-land`) and never a
//! colour.

use crate::activity_view::{Ask, Key};
use crate::backing::{PageData, SourceReport};
use crate::look;
use crate::render::esc;
use crate::settings::ConsoleSettings;
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The route of the seat activity page. Always served; RenderOptions::extras tells the menu that it answers.
pub const PATH: &str = "/activity";

/// The nav row for `/activity`. The menu's Activity row (crate::navplan::ROWS) names this key.
pub static PAGE: crate::registry::Page = crate::registry::Page {
    key: "activity",
    path: PATH,
    title: "Activity",
    words: "busy share history",
    state: "stable",
    cli: "this page with ?format=json; the seat activity graph reads the chat store",
    reader: "activity_page.read",
    source: crate::registry::SourceKind::Activity,
    supports_stream: false,
    parts: &[],
};
/// Seat share rows drawn inline; the others stand behind one press.
pub(crate) const ROWS_MAX: usize = 24;
/// The reader refreshes the document on each read; a document whose own stamp is older than this reads stale,
/// never fresh (the stamp is the read's `at_epoch`, so this fires only when the reader itself ran long ago).
const STALE_S: f64 = 900.0;

fn local_time(zone: &fleetd_infra::time::Zone, t: i64) -> String {
    let local = t + zone.offset_at(t);
    let (_, m, d) = fleetd_infra::time::civil_from_days(local.div_euclid(86400));
    let sod = local.rem_euclid(86400);
    let (h, mi) = (sod / 3600, (sod % 3600) / 60);
    format!(
        "{m:02}-{d:02} {}:{mi:02}{} {}",
        if h % 12 == 0 { 12 } else { h % 12 },
        if h < 12 { "AM" } else { "PM" },
        zone.abbr_at(t)
    )
}

pub fn read(chat: Option<&crate::chat::ChatPage>, global: &Path, state_root: &Path) -> PageData {
    let (activity, activity_why, graph_path) = match chat {
        Some(chat) => {
            let path = fleetd_chat::activity::cache_path(chat.chat_dir());
            match chat.activity_doc() {
                Ok(doc) => {
                    let mut a = doc.as_object().cloned().unwrap_or_default();
                    a.remove("why");
                    (Some(a), None, path)
                }
                Err(why) => (None, Some(why), path),
            }
        }
        None => (None, Some("the console has no chat page bound".to_owned()), PathBuf::from("<chat-store>")),
    };
    let mut facts = Map::new();
    facts.insert(
        "activity".into(),
        json!({
            "ok": activity.is_some(),
            "doc": activity.map_or(Value::Null, Value::Object),
            "why": Value::from(activity_why.clone()),
        }),
    );
    let (state, graph_source) = match activity_why {
        Some(why) => ("unknown".to_owned(), SourceReport::unknown("seat activity graph", &graph_path, true, why)),
        None => ("ok".to_owned(), SourceReport::ready("seat activity graph", &graph_path, true, 0)),
    };
    let mut data = PageData { state, sources: vec![graph_source], facts };
    crate::activity_lanes::enrich(&mut data, global, state_root);
    data
}

/// Overlay canonical `/seats` live state onto `/activity`'s per-seat rows.
pub(crate) fn overlay_live_seats(data: &mut PageData, seats: &PageData, fresh: bool) {
    if seats.state != "ok" { return; }
    let records = seats.facts.get("records").and_then(Value::as_array);
    let live_now: std::collections::BTreeSet<&str> = records
        .into_iter()
        .flatten()
        .filter(|r| {
            let st = r.get("state").and_then(Value::as_str).unwrap_or("");
            crate::pages_people_trace::says_working(st) || st == "Listening"
        })
        .filter_map(|r| r.get("seat").and_then(Value::as_str))
        .collect();
    // Only a fresh successful read says Crashed with enough weight to clear a live sample. Unknown, absence,
    // `Cut off` and a held row are no confirmed crash.
    let crashed: std::collections::BTreeSet<&str> = if fresh {
        records
            .into_iter()
            .flatten()
            .filter(|r| r.get("state").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(fleetd_seats::state::CRASHED)))
            .filter_map(|r| r.get("seat").and_then(Value::as_str))
            .collect()
    } else {
        std::collections::BTreeSet::new()
    };
    if live_now.is_empty() && crashed.is_empty() { return; }
    if let Some(rows) = data.facts.get_mut("activity").and_then(|a| a.get_mut("doc")).and_then(|d| d.get_mut("seats")).and_then(Value::as_array_mut) {
        for row in rows {
            if let Some(s) = row.get("seat").and_then(Value::as_str) {
                if crashed.contains(s) {
                    // The confirmed reading takes precedence for this one seat; the row keeps its own sample
                    // history either way (the census warning still stands for every other row).
                    row["live"] = Value::Bool(false);
                    row["crash_confirmed"] = Value::Bool(true);
                } else if live_now.contains(s) {
                    row["live"] = Value::Bool(true);
                }
            }
        }
    }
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

/// The page's tabs in the order they are drawn: the word in the address (`?tab=<key>`; the first tab is the bare
/// address) and the word on the tab. The chart is first and is what the bare address shows.
pub const TABS: [(&str, &str); 2] = [
    ("chart", "Activity"),
    ("seats", "Per agent"),
];

/// The page under `route`, showing the tab its address names.
pub fn draw(data: &PageData, route: &str, query: &serde_json::Map<String, Value>, settings: &ConsoleSettings) -> String {
    let on = look::tab_on(&TABS, query);
    format!(
        "{}{}<p class=\"sub\"><a class=\"pill\" href=\"/nodes\">Machine history</a></p>",
        crate::navplan::strip(PAGE.key, route, query, true),
        look::sheet(on, &if on == "chart" { chart_body(data, &Ask::read(route, query, settings), settings) } else { tab_html(data, on, settings) }),
    )
}

/// The owner's own clock: the zone this page's times read in, the one the chart's axis and heading already name
/// (`clock.zone`, [`crate::decisions::owner_zone`]). The footnote of the same page reads it too, so the page never
/// says one zone and stamps another.
fn zone_of(settings: &ConsoleSettings) -> fleetd_infra::time::Zone {
    crate::decisions::owner_zone(settings)
}

/// One tab's body.
fn tab_html(data: &PageData, tab: &str, settings: &ConsoleSettings) -> String {
    let act = data.facts.get("activity").unwrap_or(&Value::Null);
    let zone = zone_of(settings);
    match tab {
        "seats" => activity_html(act, seats_table, &zone),
        _ => chart_body(data, &Ask::read(PATH, &Map::new(), settings), settings),
    }
}

/// The first screen: the chart by agents or by lanes, under one switch whose choice is in the address.
fn chart_body(data: &PageData, ask: &Ask, settings: &ConsoleSettings) -> String {
    if ask.lanes {
        return crate::activity_view::lanes_sheet(data.facts.get("lanes").unwrap_or(&Value::Null), ask, settings);
    }
    let zone = zone_of(settings);
    activity_html(data.facts.get("activity").unwrap_or(&Value::Null), |doc, zone| chart_sheet(doc, ask, zone), &zone)
}

/// A section drawn from the activity document, or the document's why when it did not read. `zone` is the owner's
/// clock every time this section stamps, the zone the chart's axis and heading already name.
fn activity_html(act: &Value, draw: impl Fn(&Value, &fleetd_infra::time::Zone) -> String, zone: &fleetd_infra::time::Zone) -> String {
    if act.get("ok").and_then(Value::as_bool) == Some(true) {
        return draw(act.get("doc").unwrap_or(&Value::Null), zone);
    }
    let why = act.get("why").and_then(Value::as_str).filter(|w| !w.is_empty());
    let words = match why {
        Some(why) => format!("Not read: {}", esc(why)),
        None => "Not read: the activity did not read".to_owned(),
    };
    format!("<h2>Activity</h2><p class=\"notice warn\">{words}</p>")
}

/// A kind with less than this share of all the agent time is one of the small ones.
const MINOR_SHARE: f64 = 0.06;

/// The agents view: the chart, then the key with each category's share of all the agent time (or, with a bar on, its
/// agents in that half hour), then the footnote.
fn chart_sheet(doc: &Value, ask: &Ask, zone: &fleetd_infra::time::Zone) -> String {
    let head = ask.head("what each agent worked on, agents per half hour");
    let step_s = doc.get("bucket_s").and_then(Value::as_i64).unwrap_or(1800);
    let all: Vec<i64> = doc.get("buckets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    let cats = categories(doc);
    let skip = all.len().saturating_sub((ask.hours() * 3600 / step_s.max(1)) as usize + 1);
    let buckets = &all[skip..];
    let columns: Vec<(&String, &String, Option<Vec<f64>>)> = cats
        .iter()
        .map(|(key, label)| {
            let col = doc.get("stack").and_then(|s| s.get(key)).and_then(Value::as_array).filter(|c| c.len() == all.len());
            (key, label, col.map(|c| c[skip..].iter().map(|v| v.as_f64().unwrap_or(0.0)).collect()))
        })
        .collect();
    if buckets.is_empty() || columns.iter().all(|c| c.2.is_none()) {
        return format!("{head}<p class=\"notice warn\">Nothing recorded yet.</p>");
    }
    // A project's key carries the place of its colour ("p3:name"); the address says the name, as the lanes view does.
    fn word(key: &str) -> &str { key.split_once(':').map_or(key, |k| k.1) }
    let mut ask = ask.clone();
    ask.only.retain(|n| cats.iter().any(|(key, _)| word(key) == n));
    let on = ask.on(buckets, step_s);
    let total: f64 = columns.iter().filter_map(|c| c.2.as_ref()).flatten().sum();
    // A phone shows the small kinds as one grey group, stacked together, and names the three leading ones.
    let sum = |values: &Option<Vec<f64>>| values.as_ref().map_or(0.0, |v| v.iter().sum::<f64>());
    let minor = |key: &str, values: &Option<Vec<f64>>| key != "quiet" && sum(values) < total * MINOR_SHARE;
    let mut shown: Vec<_> = columns.iter().filter(|c| ask.shows(word(c.0))).collect();
    shown.sort_by_key(|c| if c.0 == "quiet" { 2 } else { u8::from(minor(c.0, &c.2)) });
    let mut leading: Vec<_> = shown.iter().filter(|c| c.0 != "quiet" && !minor(c.0, &c.2)).collect();
    leading.sort_by(|a, b| sum(&b.2).total_cmp(&sum(&a.2)));
    let lead: Vec<String> = leading.iter().take(3).map(|c| c.1.clone()).collect();
    let series: Vec<look::Series> = shown
        .iter()
        .filter_map(|(key, label, values)| {
            Some(look::Series { color: color(key), label: (*label).clone(), values: values.clone()?, href: ask.alone(word(key)) })
        })
        .collect();
    let bar = ask.bar();
    let mut chart = look::stacked_bars(&look::Bars { step_s, href: Some(&bar), on, lead: &lead, ..look::Bars::of(buckets, &series, "Stacked bars: agents by kind of work, over time", &ask.zone) });
    let keys: Vec<Key> = columns
        .iter()
        .filter(|(_, _, values)| values.as_ref().is_none_or(|v| v.iter().any(|v| *v > 0.0)))
        .map(|(key, label, values)| {
            let share = values.as_ref().map_or_else(|| "unread".to_owned(), |v| pct(v.iter().sum::<f64>() / total.max(1.0)));
            let at = |i: usize| values.as_ref().and_then(|v| v.get(i)).map_or_else(|| "unread".to_owned(), |n| look::nice(*n));
            Key { name: word(key).to_owned(), label: (*label).clone(), color: color(key), figure: on.map_or(share, at) }
        })
        .collect();
    let moment = ask.steps(buckets, step_s).map_or(String::new(), |when| {
        let up: f64 = series.iter().filter_map(|s| s.values.get(on?)).sum();
        format!("<p class=\"moment\">{when} <b>{}</b> agents</p>", look::nice(up))
    });
    let (how, warns) = notes_of(doc, zone);
    let mut key_html = ask.key(&keys, None);
    for c in columns.iter().filter(|c| minor(c.0, &c.2)) {
        let paint = color(c.0);
        chart = chart.replace(&format!("<path style=\"stroke:{paint}\""), &format!("<path class=\"m\" style=\"stroke:{paint}\""));
        key_html = key_html.replace(&format!("<i style=\"background:{paint}\">"), &format!("<i class=\"m\" style=\"background:{paint}\">"));
    }
    format!("{head}{chart}{moment}{key_html}{warns}<details><summary>How this is counted</summary>{}<p class=\"sub\">{how}</p></details>", meanings(doc))
}

/// What counts in each category: the hover's words, for a screen with no hover. A project's name (a `key` with
/// `:`) needs none.
fn meanings(doc: &Value) -> String {
    let cats = categories(doc);
    let mut rows = String::new();
    for (key, label) in &cats {
        if let Some(a) = about(doc, key).filter(|_| !key.contains(':')) {
            let _ = write!(rows, "<tr><td>{}</td><td>{}</td></tr>", esc(label), esc(&a));
        }
    }
    if rows.is_empty() {
        return String::new();
    }
    format!("<table><tr><th>Word</th><th>What counts</th></tr>{rows}</table>")
}

fn about(doc: &Value, key: &str) -> Option<String> {
    let label = categories(doc).into_iter().find(|c| c.0 == key)?.1;
    crate::activity_lanes::about(key, &label)
}

/// The category's whole count over the window, when its column reads.
fn category_total(doc: &Value, key: &str) -> Option<i64> {
    let col = doc.get("stack")?.get(key)?.as_array()?;
    Some(col.iter().filter_map(Value::as_i64).sum())
}

/// The key of the per-agent table: each category and its share of all the agent time.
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
        if category_total(doc, key) == Some(0) {
            continue;
        }
        let title = about(doc, key).unwrap_or_default();
        let _ = write!(out, "<span title=\"{}\">{}{} <b>{share}</b></span>", esc(&title), look::swatch(color(key)), esc(label));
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

/// The category's colour token; assets/console_charts.css holds the colours, light and dark.
fn color(key: &str) -> &'static str {
    if let Some(named) = crate::activity_lanes::color_of(key) {
        return named;
    }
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

/// The section's footnote: what a bucket's category means, when the document was
/// generated — a stalled writer reads stale, never fresh — and the presence warnings it carries. These are the
/// notes activity.py writes beside its numbers, which the old board prints under its chart. `zone` is the owner's
/// clock, the zone the chart's axis and heading already name, so the footnote never stamps another one.
fn footnote(doc: &Value, zone: &fleetd_infra::time::Zone) -> String {
    let (inner, warns) = notes_of(doc, zone);
    format!("<p class=\"sub\">{inner}</p>{warns}")
}

/// The footnote's sentence, and apart from it what must be seen without a press: a document gone stale, and its warnings.
fn notes_of(doc: &Value, zone: &fleetd_infra::time::Zone) -> (String, String) {
    let mut inner = String::from(
        "Blue shades are fleet's own work by kind; every other colour is another project. An agent's half hour takes the kind its chat posts speak of most; an agent that is up and posted nothing reads quiet",
    );
    let mut stale = false;
    if let Some(at) = doc.get("at_epoch").and_then(Value::as_f64) {
        let when = local_time(zone, at.floor() as i64);
        let age = fleetd_infra::time::UtcTimestamp::now().map(|n| n.as_unix_f64() - at);
        stale = age.is_some_and(|s| s > STALE_S);
        let label = age.filter(|s| *s >= 0.0).map(fleetd_infra::time::age_hm).unwrap_or_else(|| "age unknown".into());
        let _ = write!(inner, "; generated {} ({label})", esc(&when));
    }
    let mut out = String::new();
    if stale {
        out.push_str("<p class=\"sub\"><span class=\"pill warn\">stale</span> this page's document was not read again</p>");
    }
    let warns: Vec<&str> = ["live_warning", "roster_warning"]
        .iter()
        .filter_map(|k| doc.get(k).and_then(Value::as_str))
        .filter(|w| !w.trim().is_empty())
        .collect();
    if !warns.is_empty() {
        let _ = write!(out, "<p class=\"notice warn\">{}</p>", esc(&warns.join(" · ")));
    }
    (inner, out)
}

/// Per seat: how it spent the buckets it was present in, as one bar and as numbers. The producer leaves out a category
/// the seat never worked in, so a missing share is 0; a row with no share map at all is unread and says so.
fn seats_table(doc: &Value, zone: &fleetd_infra::time::Zone) -> String {
    let mut cats = categories(doc);
    let named = cats.iter().any(|(key, _)| key.contains(':'));
    if named {
        // A seat has one project, named in its own column: one column holds the work of whichever it is.
        cats.retain(|(key, _)| !key.contains(':'));
        cats.push(("project".into(), "own project's work".into()));
    }
    let seats = doc.get("seats").and_then(Value::as_array).cloned().unwrap_or_default();
    let head = "<h2>Share per agent <small>how each agent spent the hours it was present, last 48 h</small></h2>";
    if seats.is_empty() {
        return format!("{head}<p class=\"sub\">No agent wrote anything in the last 48 hours.</p>{}", footnote(doc, zone));
    }
    // An unread or expired census gives the producer an empty live set, not evidence of inactivity.
    let census_warned = doc.get("live_warning").and_then(Value::as_str).is_some_and(|w| !w.trim().is_empty());
    let hours_per_bucket = doc.get("bucket_s").and_then(Value::as_f64).unwrap_or(1800.0) / 3600.0;
    let window_h = doc.get("window_s").and_then(Value::as_f64).filter(|w| w.is_finite() && *w > 0.0).map(|w| w / 3600.0);
    let row = |s: &Value| {
        let crash_confirmed = s.get("crash_confirmed").and_then(Value::as_bool) == Some(true);
        let marker = match s.get("live").and_then(Value::as_bool) {
            Some(true) => "",
            Some(false) if !census_warned || crash_confirmed => " <small>not live</small>",
            _ => " <small>not known whether it runs</small>",
        };
        let hours = s.get("buckets_present").and_then(Value::as_f64).map_or_else(|| "unread".into(), |b| {
            let h = b * hours_per_bucket;
            format!("{:.1}", window_h.map_or(h, |cap| h.min(cap)))
        });
        // The bar is the whole of it: the legend names the colours, and each part says its share on hover.
        let bar = match s.get("share").and_then(Value::as_object) {
            Some(share) => {
                let mut parts = String::new();
                for (key, label) in &cats {
                    let mine = if key == "project" { share.keys().find(|k| k.contains(':')).map(String::as_str) } else { Some(key.as_str()) };
                    let part = mine.and_then(|k| share.get(k)).and_then(Value::as_f64).unwrap_or(0.0);
                    if part > 0.0 {
                        let _ = write!(parts, "<i title=\"{} {}\" style=\"width:{:.1}%;background:{}\"></i>", esc(label), pct(part), part * 100.0, color(mine.unwrap_or(key)));
                    }
                }
                format!("<div class=\"sbar\">{parts}</div>")
            }
            None => "not read".into(),
        };
        // Under the agent's name, so that every column fits a phone.
        let project = if named { format!(" <small>{}</small>", esc(s.get("project").and_then(Value::as_str).unwrap_or("unread"))) } else { String::new() };
        format!(
            "<tr><td><code>{}</code>{project}{marker}</td><td>{bar}</td><td class=\"num\">{}</td><td class=\"num\">{hours}</td></tr>",
            esc(s.get("seat").and_then(Value::as_str).unwrap_or("unnamed")),
            n_or_q(s.get("posts")),
        )
    };
    let table = |seats: &[Value]| format!("<div class=\"scroll\"><table class=\"act\"><tr><th>Agent</th><th>Share</th><th class=\"num\">Posts</th><th class=\"num\">Hours</th></tr>{}</table></div>", seats.iter().map(row).collect::<String>());
    let (first, more) = seats.split_at(seats.len().min(ROWS_MAX));
    let tail = if more.is_empty() { String::new() } else { format!("<details><summary>{} more agents</summary>{}</details>", more.len(), table(more)) };
    format!("{head}{}{}{tail}{}", legend(doc), table(first), footnote(doc, zone))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(data: &PageData, word: &str) -> String {
        draw(data, PATH, json!({"tab": word}).as_object().unwrap(), &ConsoleSettings::default())
    }

    /// Every tab's body as the console draws it, in tab order.
    fn one_page(data: &PageData) -> String {
        TABS.iter().map(|(key, _)| tab_html(data, key, &ConsoleSettings::default())).collect()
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

    fn ready_activity() -> PageData {
        let mut facts = Map::new();
        facts.insert("activity".into(), json!({"ok": true, "doc": activity_doc()}));
        PageData { state: "ok".into(), sources: Vec::new(), facts }
    }

    #[test]
    fn the_chart_is_the_first_section_of_the_page() {
        let data = ready_activity();
        let html = draw(&data, PATH, &serde_json::Map::new(), &ConsoleSettings::default());
        let section = html.split("<section").nth(1).expect("a section");
        assert!(section.contains("class=\"stack-chart\"") && section.contains("<svg"), "the first section is the chart: {html}");
        let chart_at = html.find("stack-chart").unwrap();
        for later in ["<table", "class=\"legend\"", "class=\"sub\"", "class=\"notice"] {
            assert!(html.find(later).is_none_or(|at| at > chart_at), "{later} comes before the chart: {html}");
        }
    }

    /// The axis speaks the owner's clock (`clock.zone`), so the chart names the zone its times are in.
    #[test]
    fn the_chart_names_the_zone_its_times_are_in() {
        let _clock = fleetd_infra::time::hold_test_clock();
        let data = ready_activity();
        let html = tab(&data, "chart");
        // The heading reads the owner's zone (clock.zone), not the host's.
        let settings = ConsoleSettings::default();
        let zone = crate::decisions::owner_zone(&settings);
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let abbr = zone.abbr_at(now);
        if abbr.is_empty() {
            fleetd_infra::not_run_here!("needs a time zone that has a name");
            return;
        }
        assert!(html.contains(&format!("last 48 h ({abbr})")), "the heading names the zone: {html}");
    }

    /// Each tab is a plain link with an address of its own, marks itself, and shows its own section only.
    #[test]
    fn every_tab_has_its_own_address_and_needs_no_script() {
        let data = ready_activity();
        let mut bodies = std::collections::BTreeSet::new();
        for (key, label) in TABS {
            let html = tab(&data, key);
            let href = if key == "chart" { PATH.to_owned() } else { format!("{PATH}?tab={key}") };
            assert!(html.contains(&format!("aria-current=\"page\" href=\"{href}\">{label}</a>")), "{key} marks its own link: {html}");
            assert_eq!(html.matches("aria-current=\"page\"").count(), 1, "one tab is on: {html}");
            assert_eq!(html.matches("<section").count(), 1, "{key} draws one section: {html}");
            assert!(!html.contains("<script") && !html.contains("onclick"), "{key} needs no script: {html}");
            bodies.insert(tab_html(&data, key, &ConsoleSettings::default()));
        }
        assert_eq!(bodies.len(), TABS.len(), "no two tabs draw the same body");
        assert_eq!(tab(&data, "no-such-tab"), draw(&data, PATH, &serde_json::Map::new(), &ConsoleSettings::default()), "an unknown tab shows the chart");
    }

    /// A category the seat never worked in is 0; a row the document has no share for reads "not read". Never "?".
    #[test]
    fn a_missing_share_is_zero_and_an_unread_one_says_why() {
        let mut doc = activity_doc();
        doc["seats"] = json!([
            {"seat": "seat-a", "buckets_present": 6, "posts": 10, "live": true, "share": {"land": 0.996, "coord": 0.004}},
            {"seat": "seat-b", "posts": 1, "live": true}
        ]);
        doc["categories"].as_array_mut().unwrap().push(json!({"key": "coord", "label": "coordination"}));
        let html = seats_table(&doc, &crate::decisions::owner_zone(&ConsoleSettings::default()));
        assert!(html.contains("<code>seat-a</code>"), "seat names read in code font: {html}");
        assert!(html.contains("title=\"coordination &lt;1%\""), "a small share is not 0: {html}");
        assert!(html.contains("not read"), "{html}");
        assert!(!html.contains("?</td>") && !html.contains(">?<"), "{html}");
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
        std::fs::write(chat_dir.join(".roster.json"), r#"{"fleet-a": {"attendance": {}}, "fleet-b": {"attendance": {}}}"#).unwrap();
        let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
        let row = |from: &str, id: &str, text: &str| {
            format!("{}\n", json!({"from": from, "id": id, "text": text, "ts": ts}))
        };
        std::fs::write(chat_dir.join("ops.jsonl"),
            row("fleet-a", "a1", "the train landed on main")
                + &row("fleet-b", "b1", "hello there, dispatch the next seat")).unwrap();
        (crate::chat::ChatPage::new(&chat_dir, &root), root)
    }

    #[test]
    fn the_word_current_is_not_on_the_page() {
        let (chat, root) = chat_page("word");
        let data = read(Some(&chat), &root, &root);
        let html = one_page(&data);
        assert!(!html.to_ascii_lowercase().contains("current"), "the word current must not be on the page: {html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn activity_reads_standalone_and_links_node_history() {
        let (chat, root) = chat_page("draw");
        let data = read(Some(&chat), &root, &root);
        assert_eq!(data.state, "ok");
        let html = one_page(&data);
        assert!(html.contains("landing &amp; release"), "{html}");
        assert!(html.contains("<svg"), "{html}");
        assert!(html.contains("fleet-a") && html.contains("100%"), "{html}");
        assert!(html.contains("per half hour") && html.contains("48 h"), "{html}");
        assert!(tab(&data, "chart").contains("<a class=\"pill\" href=\"/nodes\">Machine history</a>"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_chat_page_is_unknown_never_empty() {
        let root = std::env::temp_dir().join(format!("act-page-nochat-{}", std::process::id()));
        let missing = read(None, &root, &root);
        assert_eq!(missing.state, "unknown");
        let graph = missing.sources.iter().find(|s| s.name == "seat activity graph");
        assert!(graph.is_some_and(|s| s.state == "unknown"), "the activity graph source must read unknown: {:?}", missing.sources);
        let html = one_page(&missing);
        assert!(html.contains("Not read") && html.contains("no chat page bound"), "{html}");
    }

    #[test]
    fn the_footnote_says_when_the_graph_was_generated_and_names_its_warnings() {
        if !std::path::Path::new("/usr/share/zoneinfo/Asia/Tokyo").exists() {
            fleetd_infra::not_run_here!("zoneinfo missing: /usr/share/zoneinfo/Asia/Tokyo");
            return;
        }
        let mut doc = activity_doc();
        doc["at_epoch"] = json!(1_705_320_000.0);
        doc["services"] = json!({"senders": 4, "posts": 40});
        doc["live_warning"] = json!("roster census not used: last written 45 min ago");
        let settings = ConsoleSettings { clock_zone: "Asia/Tokyo".into(), ..Default::default() };
        let zone = zone_of(&settings);
        let html = activity_html(&json!({"ok": true, "doc": doc}), seats_table, &zone);
        assert!(html.contains("generated"), "{html}");
        assert!(html.contains("01-15 9:00PM JST"), "the stamp must read in clock.zone (Tokyo), not the host's: {html}");
        assert!(!html.contains("12:00PM"), "the host's own hour must not stand in: {html}");
        assert!(!html.contains("service senders"), "{html}");
        assert!(html.contains("roster census not used"), "{html}");
        assert!(html.contains("pill warn\">stale"), "a 2024 document is far past the reader's cadence: {html}");
    }

    #[test]
    fn unread_census_is_unknown_not_evidence_that_a_seat_is_not_live() {
        let mut doc = activity_doc();
        doc["at_epoch"] = json!(fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64());
        doc["roster_warning"] = Value::Null;
        doc["live_warning"] = json!("roster census unread");
        doc["seats"][0]["live"] = json!(false);
        let html = activity_html(&json!({"ok": true, "doc": doc}), seats_table, &crate::decisions::owner_zone(&ConsoleSettings::default()));
        assert!(html.contains("roster census unread"), "{html}");
        assert!(!html.contains("not live"), "{html}");
        assert!(html.contains("not known whether it runs"), "{html}");
    }

    #[test]
    fn a_stale_document_is_marked_and_a_seat_not_live_says_so() {
        let mut doc = activity_doc();
        doc["at_epoch"] = json!(1_600_000_000.0); // 2020: far past any refresh cadence
        doc["seats"].as_array_mut().unwrap().push(
            json!({"seat": "seat-b", "buckets_present": 3, "posts": 2, "live": false, "share": {"land": 1.0}}),
        );
        let html = activity_html(&json!({"ok": true, "doc": doc}), seats_table, &crate::decisions::owner_zone(&ConsoleSettings::default()));
        assert!(html.contains("pill warn\">stale"), "a document this old must read stale: {html}");
        assert!(html.contains("seat-b") && html.contains("not live"), "{html}");
    }

    #[test]
    fn chart_uses_compact_stroked_bars_and_grouped_axes_at_live_scale() {
        let html = chart_sheet(&live_scale_doc(1_797_919_200), &Ask::read(PATH, &Map::new(), &ConsoleSettings::default()), &crate::decisions::owner_zone(&ConsoleSettings::default()));
        let svg = &html[html.find("<svg").unwrap()..html.find("</svg>").unwrap()];
        assert!(!svg.contains("<text"), "text in a stretched SVG is squeezed at 390 px: {svg}");
        assert_eq!(svg.matches("<path style=").count(), 9, "one path per category: {svg}");
        assert_eq!(svg.matches("<title>").count(), 97, "every bar says what it holds: {svg}");
        assert!(!svg.contains('#'), "a colour outside console_charts.css: {svg}");
        assert!(html.len() < 28_000, "97 buckets of 9 categories: {} B", html.len());
    }

    #[test]
    fn one_page_bounds_full_live_activity_html() {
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
        let facts = json!({
            "activity": {"ok": true, "doc": {"buckets": buckets, "categories": cats, "stack": stack, "seats": seats}}
        });
        let data = PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() };
        let html = one_page(&data);
        for (key, _) in TABS {
            let body = tab(&data, key);
            assert!(body.len() < 27_000, "full live {key} body too heavy: {} B", body.len());
        }
        assert!(html.contains("<summary>4 more agents</summary>"), "seats share tail must report omitted rows: {html}");
    }

    #[test]
    fn fresh_agents_crash_overrules_activitys_old_live_marker() {
        let mut data = ready_activity();
        data.facts.get_mut("activity").unwrap()["doc"]["seats"] = json!([
            {"seat":"a","live":true}, {"seat":"b","live":false}, {"seat":"no-match","live":true}
        ]);
        let seats = PageData::ready(
            vec![SourceReport::ready("seat records", Path::new("seats"), true, 0)],
            Map::from_iter([("records".into(), json!([
                {"seat":"a","state":"Crashed"}, {"seat":"b","state":"Working"}
            ]))]),
        );
        overlay_live_seats(&mut data, &seats, true);
        let rows = &data.facts["activity"]["doc"]["seats"];
        assert_eq!(rows[0]["live"], false, "confirmed crash replaces a live sample");
        assert_eq!(rows[0]["crash_confirmed"], true, "the row carries its confirmed reading");
        assert_eq!(rows[1]["live"], true, "keep the positive overlay");
        assert_eq!(rows[2]["live"], true, "an absent record does not say crashed");
        assert!(rows[2].get("crash_confirmed").is_none(), "an unconfirmed row carries no confirmed marker");
    }

    /// The same roster as a held (stale) read: a held row is no confirmed crash, so nothing is cleared.
    #[test]
    fn a_held_agents_read_does_not_clear_the_live_marker() {
        let mut data = ready_activity();
        data.facts.get_mut("activity").unwrap()["doc"]["seats"] = json!([
            {"seat":"a","live":true}, {"seat":"b","live":false}, {"seat":"no-match","live":true}
        ]);
        let seats = PageData::ready(
            vec![SourceReport::ready("seat records", Path::new("seats"), true, 0)],
            Map::from_iter([("records".into(), json!([
                {"seat":"a","state":"Crashed"}, {"seat":"b","state":"Working"}
            ]))]),
        );
        overlay_live_seats(&mut data, &seats, false);
        let rows = &data.facts["activity"]["doc"]["seats"];
        assert_eq!(rows[0]["live"], true, "a held read is no confirmed crash");
        assert_eq!(rows[1]["live"], true, "the positive overlay still stands");
        assert_eq!(rows[2]["live"], true, "an absent record does not say crashed");
    }

    /// A census warning masks the confirmed false for every row but the confirmed one: seat a still reads
    /// "not live", the unconfirmed row still says its status is not known, and the warning stands.
    #[test]
    fn a_confirmed_crash_reads_not_live_beside_the_census_warning() {
        let mut data = ready_activity();
        data.facts.get_mut("activity").unwrap()["doc"]["seats"] = json!([
            {"seat":"a","live":true}, {"seat":"c","live":false}
        ]);
        data.facts.get_mut("activity").unwrap()["doc"]["live_warning"] = json!("roster census unread");
        let seats = PageData::ready(
            vec![SourceReport::ready("seat records", Path::new("seats"), true, 0)],
            Map::from_iter([("records".into(), json!([{"seat":"a","state":"Crashed"}]))]),
        );
        overlay_live_seats(&mut data, &seats, true);
        let html = tab(&data, "seats");
        assert!(html.contains("roster census unread"), "the census warning still stands: {html}");
        assert!(html.contains("not live"), "the confirmed seat reads not live: {html}");
        assert!(html.contains("not known whether it runs"), "the unconfirmed row is still unknown: {html}");
    }

    /// danger: false-green: without this check, 97 half-hour buckets report 48.5 hours inside "last 48 h".
    #[test]
    fn seats_table_caps_hours_at_window_duration() {
        let mut doc = activity_doc();
        doc["seats"] = json!([{"seat": "seat-a", "buckets_present": 97, "posts": 10, "live": true, "share": {"land": 1.0}}]);
        let html = seats_table(&doc, &crate::decisions::owner_zone(&ConsoleSettings::default()));
        assert!(html.contains(">48.0<") && !html.contains(">48.5<"), "{html}");
    }
}