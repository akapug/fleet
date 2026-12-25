//! THE SECTIONS ANSWER ONLY WHILE THEIR SOURCES READ. A source that does not read is UNKNOWN with its why, never an
//! empty chart and never a guess; a category a seat never worked in is 0, not "?".
//!
//! Colours live in one file, assets/console_look.css; the chart names a category's token (`--c-land`) and never a
//! colour.

use crate::backing::{PageData, SourceReport};
use crate::look;
use crate::render::esc;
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
pub fn draw(data: &PageData, route: &str, query: &serde_json::Map<String, Value>) -> String {
    let on = look::tab_on(&TABS, query);
    format!(
        "{}{}<p class=\"sub\"><a href=\"/nodes\">node history</a></p>",
        crate::navplan::strip(PAGE.key, route, query, true),
        look::sheet(on, &if on == "chart" { chart_body(data, route, query.get("by").and_then(Value::as_str) == Some("lanes")) } else { tab_html(data, on) }),
    )
}

/// One tab's body.
fn tab_html(data: &PageData, tab: &str) -> String {
    let act = data.facts.get("activity").unwrap_or(&Value::Null);
    match tab {
        "seats" => activity_html(act, seats_table),
        _ => chart_body(data, PATH, false),
    }
}

/// The first screen: the chart by agents or by lanes, under one switch whose choice is in the address.
fn chart_body(data: &PageData, route: &str, by_lanes: bool) -> String {
    let act = data.facts.get("activity").unwrap_or(&Value::Null);
    let lanes = data.facts.get("lanes").unwrap_or(&Value::Null);
    activity_html(act, |doc| if by_lanes { lanes_sheet(lanes, route) } else { chart_sheet(doc, route) })
}

/// The heading and the switch: the view that is on is a word, the other a link.
fn head(route: &str, by_lanes: bool, what: &str) -> String {
    let choice = |on: bool, href: String, word: &str| {
        if on {
            format!("<b class=\"pill ok\">{word}</b>")
        } else {
            format!("<a class=\"pill\" href=\"{href}\">{word}</a>")
        }
    };
    let zone_word = fleetd_infra::time::UtcTimestamp::now()
        .map(|now| fleetd_infra::time::Zone::local().abbr_at(now.as_unix_f64() as i64))
        .filter(|abbr| !abbr.is_empty())
        .map_or_else(String::new, |abbr| format!(" ({})", esc(&abbr)));
    format!(
        "<h2>Activity <small>{what}, last 48 h{zone_word}</small></h2><p class=\"chips switch\">{}{}</p>",
        choice(!by_lanes, esc(route), "Agents"),
        choice(by_lanes, format!("{}?by=lanes", esc(route)), "Lanes")
    )
}

/// The lanes view: lanes running stacked by project, the lanes allowed as one line over them, and what is true now.
fn lanes_sheet(lanes: &Value, route: &str) -> String {
    let head = head(route, true, "lanes running, by project, per half hour");
    let nums = |v: Option<&Value>| -> Vec<Option<f64>> { v.and_then(Value::as_array).into_iter().flatten().map(Value::as_f64).collect() };
    let buckets: Vec<i64> = lanes.get("buckets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    let projects = lanes.get("projects").and_then(Value::as_array).cloned().unwrap_or_default();
    if lanes.get("ok").and_then(Value::as_bool) != Some(true) || buckets.is_empty() {
        let why = lanes.get("why").and_then(Value::as_str).unwrap_or("the lane ledger was not read");
        return format!("{head}<p class=\"notice warn\">UNKNOWN: {}</p>", esc(why));
    }
    let word = |p: &Value| p.get("name").and_then(Value::as_str).unwrap_or("unnamed").to_owned();
    let color = |p: &Value| crate::activity_lanes::project_color(p.get("color").and_then(Value::as_str).unwrap_or(""));
    let series: Vec<look::Series> = projects
        .iter()
        .map(|p| look::Series {
            color: color(p),
            about: format!("lanes of the {} project: each agent's own turn and its helpers", word(p)),
            label: word(p),
            values: nums(p.get("running")).into_iter().map(|v| v.unwrap_or(0.0)).collect(),
        })
        .collect();
    let allowed = nums(lanes.get("allowed"));
    let chart = look::stacked_bars(&buckets, &series, Some(("allowed", &allowed)), "Stacked bars: lanes running per project per half hour, with the lanes allowed as a line");
    let count = |p: &Value, k: &str| p.get(k).and_then(Value::as_i64).unwrap_or(0);
    let (run, cap) = projects.iter().fold((0, 0), |a, p| (a.0 + count(p, "now_running"), a.1 + count(p, "now_allowed")));
    let parts: String = projects
        .iter()
        .filter(|p| count(p, "now_allowed") > 0 || count(p, "now_running") > 0 || nums(p.get("running")).iter().flatten().any(|v| *v > 0.0))
        .map(|p| format!("<span>{}{} <b>{} of {}</b></span>", look::swatch(color(p)), esc(&word(p)), count(p, "now_running"), count(p, "now_allowed")))
        .collect();
    let when = match (lanes.get("newest_is_now").and_then(Value::as_bool), lanes.get("newest_at").and_then(Value::as_f64)) {
        (Some(true), _) => "Running now of allowed now".to_owned(),
        (_, Some(at)) => format!("Running of allowed at the last sample, {}", esc(&local_time(&fleetd_infra::time::Zone::local(), at as i64))),
        _ => "No sample yet".to_owned(),
    };
    let names = |k: &str| lanes.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(esc).collect::<Vec<_>>().join(", ");
    let mut note = String::from(
        "A lane is one agent's own turn or one helper of it. Each bar is the average of the one-minute samples in its half hour; a half hour with none is left blank. Agents that did not report are not counted. The allowed line adds each agent's lane limit",
    );
    if !names("unlimited").is_empty() {
        let _ = write!(note, "; {} is set so high (100 or more) that it is no real limit, so only what it ran is counted", names("unlimited"));
    }
    let paused = lanes.get("paused").and_then(Value::as_array).map_or(0, Vec::len);
    if paused > 0 {
        let _ = write!(note, "; while an agent was paused only what it ran is counted ({paused} agents were paused at some time here; only each one's newest pause is known)");
    }
    note.push_str(". It does not show whether an account has credit left.");
    format!("{head}{chart}<p>{when}: <b>{run} of {cap}</b></p><p class=\"legend\">{parts}</p><p class=\"sub\">{note}</p>")
}

/// A section drawn from the activity document, or the document's why when it did not read.
fn activity_html(act: &Value, draw: impl Fn(&Value) -> String) -> String {
    if act.get("ok").and_then(Value::as_bool) == Some(true) {
        return draw(act.get("doc").unwrap_or(&Value::Null));
    }
    let why = act.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("the activity document did not read");
    format!("<h2>Activity</h2><p class=\"notice warn\">UNKNOWN: {}</p>", esc(why))
}

/// The agents view: the chart, then the key with each category's share of all the agent time, then the footnote.
fn chart_sheet(doc: &Value, route: &str) -> String {
    format!(
        "{}{}{}{}{}",
        head(route, false, "what each agent worked on, agents per half hour"),
        chart(doc),
        legend(doc),
        meanings(doc),
        footnote(doc)
    )
}

/// What counts in each category: the hover's words, for a screen with no hover. Fleet work kinds and quiet keep their
/// own explanation; per-project series (`key` containing `:`) collapse into one shared line instead of repeating the
/// same boilerplate bullet for every project.
fn meanings(doc: &Value) -> String {
    let cats = categories(doc);
    let mut rows = String::new();
    let mut has_projects = false;
    for (key, label) in &cats {
        if key.contains(':') {
            has_projects = true;
            continue;
        }
        if let Some(a) = about(doc, key) {
            let _ = write!(rows, "<li><b>{}</b>: {}</li>", esc(label), esc(&a));
        }
    }
    if has_projects {
        rows.push_str("<li><b>Other colours</b>: agents of that project that posted</li>");
    }
    if rows.is_empty() {
        return String::new();
    }
    format!("<details><summary>What the words mean</summary><ul class=\"lines\">{rows}</ul></details>")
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

fn legend(doc: &Value) -> String {
    let cats = categories(doc);
    let all: i64 = cats.iter().filter_map(|(key, _)| category_total(doc, key)).sum();
    let mut out = String::from("<p class=\"legend\">");
    let (small, named): (Vec<_>, Vec<_>) = cats.iter().partition(|(key, _)| color(key) == crate::activity_lanes::SMALL_COLOR);
    for (key, label) in named {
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
    let rest: Vec<(&str, i64)> = small.iter().filter_map(|(key, label)| category_total(doc, key).filter(|n| *n > 0).map(|n| (label.as_str(), n))).collect();
    if !rest.is_empty() {
        let names = rest.iter().map(|(label, _)| *label).collect::<Vec<_>>().join(", ");
        let share = pct(rest.iter().map(|(_, n)| n).sum::<i64>() as f64 / all.max(1) as f64);
        let _ = write!(out, "<span title=\"{}\">{}smaller projects <b>{share}</b></span>", esc(&names), look::swatch(crate::activity_lanes::SMALL_COLOR));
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

/// The chart: one bar per 30-minute bucket, each stack the seats present in it by category.
fn chart(doc: &Value) -> String {
    let buckets: Vec<i64> = doc.get("buckets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    let series: Vec<look::Series> = categories(doc)
        .into_iter()
        .filter_map(|(key, label)| {
            let col = doc.get("stack")?.get(&key)?.as_array()?;
            let values: Vec<f64> = col.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect();
            let about = about(doc, &key).unwrap_or_default();
            (values.len() == buckets.len()).then(|| look::Series { color: color(&key), label, about, values })
        })
        .collect();
    if buckets.is_empty() || series.is_empty() {
        return "<p class=\"notice warn\">UNKNOWN: the activity document carries no category stack</p>".into();
    }
    look::stacked_bars(&buckets, &series, None, "Stacked bars: agents per kind of work or project per half hour")
}

/// The section's footnote: what a bucket's category means, the service senders left out, when the document was
/// generated — a stalled writer reads stale, never fresh — and the presence warnings it carries. These are the
/// notes activity.py writes beside its numbers, which the old board prints under its chart.
fn footnote(doc: &Value) -> String {
    let mut inner = String::from(
        "Blue shades are fleet's own work by kind; every other colour is another project. An agent's half hour takes the kind its chat posts speak of most; an agent that is up and posted nothing reads quiet",
    );
    let senders = doc.pointer("/services/senders").and_then(Value::as_i64).unwrap_or(0);
    if senders > 0 {
        let posts = doc.pointer("/services/posts").and_then(Value::as_i64).unwrap_or(0);
        let _ = write!(inner, "; {senders} service senders and their {posts} posts are left out");
    }
    let mut stale = false;
    if let Some(at) = doc.get("at_epoch").and_then(Value::as_f64) {
        let zone = fleetd_infra::time::Zone::local();
        let when = local_time(&zone, at.floor() as i64);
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
        return format!("{head}<p class=\"sub\">No seat posted in the window.</p>{}", footnote(doc));
    }
    // An unread or expired census gives the producer an empty live set, not evidence of inactivity.
    let census_warned = doc.get("live_warning").and_then(Value::as_str).is_some_and(|w| !w.trim().is_empty());
    let hours_per_bucket = doc.get("bucket_s").and_then(Value::as_f64).unwrap_or(1800.0) / 3600.0;
    let row = |s: &Value| {
        let marker = match s.get("live").and_then(Value::as_bool) {
            Some(true) => "",
            Some(false) if !census_warned => " <small>not live</small>",
            _ => " <small>liveness unknown</small>",
        };
        let hours = s.get("buckets_present").and_then(Value::as_f64).map_or_else(|| "unread".into(), |b| format!("{:.1}", b * hours_per_bucket));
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
            None => "unread: the document carries no share for this seat".into(),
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
    format!("{head}{}{}{tail}{}", legend(doc), table(first), footnote(doc))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn ready_activity() -> PageData {
        let mut facts = Map::new();
        facts.insert("activity".into(), json!({"ok": true, "doc": activity_doc()}));
        PageData { state: "ok".into(), sources: Vec::new(), facts }
    }

    #[test]
    fn the_chart_is_the_first_section_of_the_page() {
        let data = ready_activity();
        let html = draw(&data, PATH, &serde_json::Map::new());
        let section = html.split("<section").nth(1).expect("a section");
        assert!(section.contains("class=\"stack-chart\"") && section.contains("<svg"), "the first section is the chart: {html}");
        let chart_at = html.find("stack-chart").unwrap();
        for later in ["<table", "class=\"legend\"", "class=\"sub\"", "class=\"notice"] {
            assert!(html.find(later).is_none_or(|at| at > chart_at), "{later} comes before the chart: {html}");
        }
    }

    /// The axis speaks the host's wall clock, so the chart names the zone its times are in.
    #[test]
    fn the_chart_names_the_zone_its_times_are_in() {
        let _clock = fleetd_infra::time::hold_test_clock();
        let data = ready_activity();
        let html = tab(&data, "chart");
        let zone = fleetd_infra::time::Zone::local();
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let abbr = zone.abbr_at(now);
        if abbr.is_empty() {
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
        assert!(html.contains("<code>seat-a</code>"), "seat names read in code font: {html}");
        assert!(html.contains("title=\"coordination &lt;1%\""), "a small share is not 0: {html}");
        assert!(html.contains("unread: the document carries no share"), "{html}");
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
        assert!(tab(&data, "chart").contains("<a href=\"/nodes\">node history</a>"), "{html}");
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
        assert!(html.contains("UNKNOWN") && html.contains("no chat page bound"), "{html}");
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
}