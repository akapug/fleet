
use crate::backing::{PageData, SourceReport};
use crate::render::esc;
use fleetd_infra::fs::read_no_follow;
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The page's route. Served only while the board's host file names its sources (crate::console_board); not a PAGES row.
pub const PATH: &str = "/activity";

pub static PAGE: crate::registry::Page = crate::registry::Page {
    key: "activity",
    path: PATH,
    title: "Activity",
    group: "",
    state: "experimental",
    cli: "this page with ?format=json; the release board's host file names its sources, and the seat activity graph reads the journal's activity.json",
    reader: "activity_page.build",
    source: crate::registry::SourceKind::Activity,
    supports_stream: false,
    parts: &[],
};
/// The document beside the board's journal (activity.py writes it next to itself, HERE = its own directory).
const DOC_FILE: &str = "activity.json";
const DOC_CAP: u64 = 8 << 20;
/// Rows drawn per table; more seats than this read "…and N more" instead of silently dropping.
const ROWS_MAX: usize = 24;
const TICK_EVERY: usize = 6;

/// The activity document's path: the board's journal, when the host file names one.
pub fn doc_path(journal: Option<&Path>) -> Option<PathBuf> {
    journal.map(|j| j.join(DOC_FILE))
}

/// The seat activity graph, what waits to land and the gates, from the board's facts plus the activity document.
pub fn build(board: &PageData, journal: Option<&Path>) -> PageData {
    let mut facts = Map::new();
    let board_ok = board.state != "unknown";
    let board_why: String = board
        .sources
        .first()
        .and_then(|s| s.why.as_deref())
        .filter(|w| !w.is_empty())
        .unwrap_or("the release board's reading did not read")
        .to_owned();
    facts.insert("board".into(), json!({"ok": board_ok, "why": if board_ok { Value::Null } else { Value::String(board_why.clone()) }}));

    // Gates, from the board's readings.
    let gates_rows: Vec<Value> = board
        .facts
        .get("gates")
        .and_then(|g| g.get("rows"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    facts.insert("gates".into(), json!({"n": gates_rows.len(), "rows": gates_rows, "why": if gates_rows.is_empty() { Value::String(board_why.clone()) } else { Value::Null }}));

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

    // The seat activity graph: activity.py's document from the journal.
    let doc = match doc_path(journal) {
        None => Err(journal_why("journal", board_why.clone())),
        Some(path) => match read_no_follow(&path, DOC_CAP, false) {
            Ok((bytes, false)) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(doc) if doc.get("schema").and_then(Value::as_str) == Some("activity/1") => Ok(doc),
                Ok(_) => Err(format!("{}: not an activity/1 document", path.display())),
                Err(e) => Err(format!("{}: {e}", path.display())),
            },
            Ok((_, true)) => Err(format!("{}: over the {DOC_CAP}-byte bound", path.display())),
            Err(e) => Err(format!("{}: {e}", path.display())),
        },
    };
    let (activity, activity_why) = match doc {
        Ok(doc) => {
            let mut a = doc.as_object().cloned().unwrap_or_default();
            a.remove("why");
            (Some(a), None)
        }
        Err(why) => (None, Some(why)),
    };
    facts.insert(
        "activity".into(),
        json!({"ok": activity.is_some(), "doc": activity.map_or(Value::Null, Value::Object), "why": Value::from(activity_why.clone())}),
    );

    let path = doc_path(journal).unwrap_or_else(|| PathBuf::from(DOC_FILE));
    let sources = match (&activity_why, board_ok) {
        (Some(why), _) => vec![SourceReport::unknown("seat activity graph", &path, true, why.clone())],
        (None, true) => vec![SourceReport::ready("seat activity graph", &path, true, 0)],
        (None, false) => vec![SourceReport::unknown("seat activity graph", &path, true, board_why.clone())],
    };
    PageData { state: "ok".into(), sources, facts }
}

fn journal_why(_key: &str, board_why: String) -> String {
    format!("no journal: {}", board_why)
}

/// A share fraction as a whole percent ("0.34" -> "34%").
fn pct(v: Option<&Value>) -> String {
    v.and_then(Value::as_f64).map(|x| format!("{}%", (x * 100.0).round() as i64)).unwrap_or_else(|| "?".into())
}

fn n_or_q(v: Option<&Value>) -> String {
    match v.and_then(Value::as_i64) {
        Some(n) => n.to_string(),
        None => "?".into(),
    }
}

fn age_s(v: Option<&Value>) -> String {
    match v.and_then(Value::as_i64) {
        Some(s) if s >= 3600 => format!("{}h", s / 3600),
        Some(s) => format!("{}m", (s + 30) / 60),
        None => "?".into(),
    }
}

/// Draw the page: gates, the seat activity graph and what waits to land.
pub fn draw(data: &PageData) -> String {
    let f = &data.facts;
    let gates = f.get("gates").cloned().unwrap_or(Value::Null);
    let queue = f.get("land_queue").cloned().unwrap_or(Value::Null);
    let act = f.get("activity").cloned().unwrap_or(Value::Null);
    let mut out = String::new();
    out.push_str(&format!(
        "<h1>Activity <small>gates, the seat activity graph and what waits to land · <a href=\"{}\">node history</a></small></h1>",
        crate::node_history::PATH
    ));
    out.push_str(&gates_html(&gates));
    out.push_str(&activity_html(&act));
    out.push_str(&land_html(&queue));
    out
}

fn gates_html(gates: &Value) -> String {
    let rows = gates.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    if rows.is_empty() {
        return format!(
            "<h2>Gates</h2><p class=\"notice warn\">UNKNOWN: {}</p>",
            esc(gates.get("why").and_then(Value::as_str).unwrap_or("gates unread"))
        );
    }
    let mut body = String::new();
    for g in &rows {
        let verdict = g.get("verdict").and_then(Value::as_str).unwrap_or("?");
        let cls = match verdict {
            "GREEN" | "PASS" | "green" | "pass" => "ok",
            "RED" | "FAIL" | "red" | "fail" | "PARTIAL" => "bad",
            _ => "warn",
        };
        let gate_n = g.get("gate").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_else(|| "?".into());
        let lanes = g.get("a_lanes_left").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_else(|| "?".into());
        let name = clean_label(g.get("name").and_then(Value::as_str).unwrap_or("?"));
        let verdict_shown = clean_label(verdict);
        body.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td><span class=\"pill {cls}\">{}</span></td><td>{}</td></tr>",
            esc(&gate_n),
            esc(&name),
            esc(&verdict_shown),
            esc(&lanes)
        ));
    }
    format!(
        "<h2>Gates</h2><table><tr><th>Gate</th><th>Name</th><th>Verdict</th><th>(a) lines on lanes</th></tr>{body}</table>"
    )
}

fn activity_html(act: &Value) -> String {
    let why = act.get("why").and_then(Value::as_str).unwrap_or("");
    if act.get("ok").and_then(Value::as_bool) != Some(true) {
        return format!(
            "<h2>Seat activity</h2><p class=\"notice warn\">UNKNOWN: {}</p><p class=\"sub\">the seat activity graph reads the journal's activity.json, written each pass (30-minute buckets, the last 48 h).</p>",
            esc(if why.is_empty() { "the activity document did not read" } else { why })
        );
    }
    let doc = act.get("doc").cloned().unwrap_or(Value::Null);
    format!(
        "<h2>Seat activity <small>what each seat worked on, 30-minute buckets, the last 48 h</small></h2>{}{}{}",
        legend(&doc),
        chart(&doc),
        seats_table(&doc)
    )
}

fn legend(doc: &Value) -> String {
    let cats = doc.get("categories").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut out = String::from("<p class=\"legend\">");
    for (i, c) in cats.iter().enumerate() {
        out.push_str(&format!(
            "<span><i style=\"background:{}\"></i>{}</span>",
            color(i, cats.len()),
            esc(&clean_label(c.get("label").and_then(Value::as_str).unwrap_or("?")))
        ));
    }
    out.push_str("</p>");
    out
}

fn clean_label(label: &str) -> String {
    let mut out = label.to_owned();
    for word in ["current ", "current"] {
        out = out.replace(word, if word.ends_with(' ') { "" } else { "port" });
    }
    out
}

/// A muted, distinguishable palette, stacked order bottom up (quiet last, drawn on top as neutral).
fn color(i: usize, n: usize) -> &'static str {
    const PAL: [&str; 9] = [
        "#5b7fa6", "#9db4c9", "#b9a37a", "#7f9c74", "#a98bb0", "#c9a6a0", "#8c8c8c", "#b06a5f", "#6a8c7a",
    ];
    PAL[i % n.min(PAL.len())]
}

/// The stacked-bar chart as inline SVG: one bar per 30-minute bucket, each stack the seats present in it by category.
fn chart(doc: &Value) -> String {
    let cats = doc.get("categories").and_then(Value::as_array).cloned().unwrap_or_default();
    let buckets = doc.get("buckets").and_then(Value::as_array).cloned().unwrap_or_default();
    let n = buckets.len();
    let cats_n = cats.len();
    let mut stack: Vec<Vec<Value>> = Vec::new();
    for c in &cats {
        let key = c.get("key").and_then(Value::as_str).unwrap_or("");
        let col = doc.pointer(&format!("/stack/{key}")).and_then(Value::as_array).cloned().unwrap_or_default();
        if col.len() == n {
            stack.push(col);
        }
    }
    if stack.is_empty() {
        return "<p class=\"notice warn\">UNKNOWN: the activity document carries no category stack</p>".into();
    }
    // The scale is the tallest stacked bar (one bucket's total across categories), not one category's 48 h sum.
    let mut bucket_totals = vec![0i64; n];
    for col in &stack {
        for (i, v) in col.iter().enumerate() {
            bucket_totals[i] += v.as_i64().unwrap_or(0);
        }
    }
    let ymax_raw = bucket_totals.iter().copied().max().unwrap_or(1).max(1);
    let (w, h, left, top, bottom) = (1240.0f64, 330.0f64, 34.0f64, 8.0f64, 34.0f64);
    let (pw, ph) = (w - left - 8.0, h - top - bottom);
    let bw = pw / n.max(1) as f64;
    let gap = if bw > 6.0 { 1.5 } else { 0.5 };
    let step = if ymax_raw > 30 { 10 } else if ymax_raw > 12 { 5 } else { 2 };
    let ymax = ((ymax_raw as f64 / step as f64).ceil() * step as f64).max(step as f64) as i64;
    let y = |v: f64| top + ph - v / ymax as f64 * ph;
    let mut svg = String::from(
        "<svg viewBox=\"0 0 1240 330\" role=\"img\" aria-label=\"Stacked bars: seats per work category per 30-minute bucket\">",
    );
    let mut g = 0i64;
    while g <= ymax {
        svg.push_str(&format!(
            "<line class=\"grid\" x1=\"{:.0}\" x2=\"{:.0}\" y1=\"{:.0}\" y2=\"{:.0}\"/><text x=\"{:.0}\" y=\"{:.0}\" text-anchor=\"end\">{g}</text>",
            left, w - 8.0, y(g as f64), y(g as f64), left - 6.0, y(g as f64) + 4.0
        ));
        g += step;
    }
    let ticks = every_sixth(&buckets);
    let mut paths: Vec<String> = vec![String::new(); stack.len()];
    let mut tick_svg = String::new();
    let rw = (bw - gap).round().max(1.0) as i64;
    for i in 0..n {
        let x = left + i as f64 * bw;
        let rx = (x + gap / 2.0).round() as i64;
        let mut acc = 0i64;
        for (ci, col) in stack.iter().enumerate() {
            let v = col.get(i).and_then(Value::as_i64).unwrap_or(0);
            if v == 0 {
                continue;
            }
            let (y0, y1) = (y(acc as f64), y((acc + v) as f64));
            let ry = (y1 + 0.5).round() as i64;
            let rh = (y0 - y1 - 1.0).max(0.5).round().max(1.0) as i64;
            let _ = write!(paths[ci], "M{rx} {ry}h{rw}v{rh}h-{rw}z");
            acc += v;
        }
        if ticks.contains(&i) {
            let label = bucket_label(doc, i);
            tick_svg.push_str(&format!(
                "<line class=\"base\" x1=\"{x:.0}\" x2=\"{x:.0}\" y1=\"{:.0}\" y2=\"{:.0}\"/><text x=\"{x:.0}\" y=\"{:.0}\" text-anchor=\"middle\">{}</text>",
                top + ph, top + ph + 5.0, top + ph + 18.0, esc(&label)
            ));
        }
    }
    for (ci, d) in paths.into_iter().enumerate() {
        if !d.is_empty() {
            svg.push_str(&format!("<path fill=\"{}\" d=\"{d}\"/>", color(ci, cats_n)));
        }
    }
    svg.push_str(&tick_svg);
    svg.push_str(&format!(
        "<line class=\"base\" x1=\"{left:.0}\" x2=\"{:.0}\" y1=\"{:.0}\" y2=\"{:.0}\"/></svg>",
        w - 8.0, top + ph, top + ph
    ));
    format!("<div class=\"act-chart\">{svg}</div>")
}

fn bucket_label(doc: &Value, i: usize) -> String {
    let epoch = doc.pointer(&format!("/buckets/{i}")).and_then(Value::as_i64).unwrap_or(0);
    let zone = fleetd_infra::time::Zone::local();
    crate::console_board::local_time(&zone, epoch)
}

fn every_sixth(buckets: &[Value]) -> Vec<usize> {
    (0..buckets.len()).filter(|i| i % TICK_EVERY == 0).collect()
}

/// Per seat: the share of its present buckets in each category (activity.py's own share rows).
fn seats_table(doc: &Value) -> String {
    let cats = doc.get("categories").and_then(Value::as_array).cloned().unwrap_or_default();
    let seats = doc.get("seats").and_then(Value::as_array).cloned().unwrap_or_default();
    if seats.is_empty() {
        return String::new();
    }
    let mut head = String::from("<tr><th>Seat</th><th>Posts</th><th>Present</th>");
    for c in &cats {
        head.push_str(&format!("<th>{}</th>", esc(&clean_label(c.get("label").and_then(Value::as_str).unwrap_or("?")))));
    }
    head.push_str("</tr>");
    let mut body = String::new();
    for s in seats.iter().take(ROWS_MAX) {
        let live = if s.get("live").and_then(Value::as_bool) == Some(true) { " live" } else { "" };
        let mut row = format!(
            "<tr><td>{}{}</td><td>{}</td><td>{}</td>",
            esc(s.get("seat").and_then(Value::as_str).unwrap_or("?")),
            esc(live),
            esc(&s.get("posts").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_else(|| "?".into())),
            esc(&s.get("buckets_present").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_else(|| "?".into()))
        );
        let share = s.get("share").cloned().unwrap_or(Value::Null);
        for c in &cats {
            let key = c.get("key").and_then(Value::as_str).unwrap_or("");
            row.push_str(&format!("<td>{}</td>", esc(&pct(share.pointer(&format!("/{key}"))))));
        }
        body.push_str(&row);
        body.push_str("</tr>");
    }
    let more = seats.len().saturating_sub(ROWS_MAX);
    let tail = if more > 0 { format!("<p class=\"sub\">…and {more} more seats (the whole share table reads ?format=json).</p>") } else { String::new() };
    format!("<h3>Per seat: share of its present buckets in each category</h3><div class=\"scroll\"><table>{head}{body}</table></div>{tail}")
}

fn land_html(queue: &Value) -> String {
    let rows = queue.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    if rows.is_empty() {
        return format!(
            "<h2>What waits to land</h2><p class=\"sub\">{} waiting, {} unproven · {}</p>",
            n_or_q(queue.get("waiting_n")),
            n_or_q(queue.get("unproven_n")),
            esc(queue.get("why").and_then(Value::as_str).unwrap_or("nothing waits"))
        );
    }
    let mut body = String::new();
    for r in &rows {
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
        let mut prio = format!("submitted {submitted} · driven {driven}");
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
            "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td><span class=\"pill {cls}\">{}</span></td><td>{}</td></tr>",
            esc(r.get("short").and_then(Value::as_str).unwrap_or("?")),
            esc(r.get("subject").and_then(Value::as_str).unwrap_or("")),
            esc(&age_s(r.get("age_s"))),
            esc(&prio),
            esc(receipt),
            esc(r.get("state").and_then(Value::as_str).unwrap_or("?"))
        ));
    }
    format!(
        "<h2>What waits to land <small>{} waiting of {}, {} unproven, +{}/-{} lines; {} driven p0</small></h2><div class=\"scroll\"><table><tr><th>Tip</th><th>Subject</th><th>Waited</th><th>Priority</th><th>Receipt</th><th>State</th></tr>{body}</table></div>",
        n_or_q(queue.get("waiting_n")),
        n_or_q(queue.get("n")),
        n_or_q(queue.get("unproven_n")),
        queue.get("lines_added").and_then(Value::as_i64).unwrap_or(0),
        queue.get("lines_removed").and_then(Value::as_i64).unwrap_or(0),
        queue.get("driven_p0_n").map_or_else(|| "?".to_owned(), |v| v.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn the_queue_heading_shows_the_total_and_driven_p0_from_the_board() {
        let mut board = board_with_gates_and_queue();
        {
            let queue = board.facts.get_mut("built").and_then(|b| b.get_mut("queue")).and_then(Value::as_object_mut).unwrap();
            queue.insert("driven_p0_n".into(), json!(1));
            queue.insert("n".into(), json!(2));
            queue.insert("waiting_n".into(), json!(1));
        }
        let dir = std::env::temp_dir().join(format!("act-page-counts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("activity.json"), serde_json::to_vec(&activity_doc()).unwrap()).unwrap();
        let data = build(&board, Some(&dir));
        let html = draw(&data);
        assert!(html.contains("1 waiting of 2, 1 unproven"), "the queue total must read from the board: {html}");
        assert!(html.contains("; 1 driven p0<"), "the driver-effective p0 count must be a number, never ?: {html}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_word_current_is_not_on_the_page() {
        let dir = std::env::temp_dir().join(format!("act-page-word-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("activity.json");
        std::fs::write(&tmp, serde_json::to_vec(&activity_doc()).unwrap()).unwrap();
        let board = board_with_gates_and_queue();
        let data = build(&board, Some(&dir));
        let html = draw(&data);
        assert!(!html.to_ascii_lowercase().contains("current"), "the word current must not be on the page: {html}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gates_the_graph_and_what_waits_draw_together() {
        let dir = std::env::temp_dir().join(format!("act-page-draw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("activity.json");
        std::fs::write(&tmp, serde_json::to_vec(&activity_doc()).unwrap()).unwrap();
        let board = board_with_gates_and_queue();
        let data = build(&board, Some(&dir));
        assert_eq!(data.state, "ok");
        let html = draw(&data);
        // Gates, from the board's readings.
        assert!(html.contains("land keeps main green") && html.contains("GREEN"), "{html}");
        assert!(html.contains("console walk") && html.contains("RED"), "{html}");
        // The activity graph: the legend, the SVG chart and the per-seat share table.
        assert!(html.contains("landing &amp; release"), "{html}");
        assert!(html.contains("<svg"), "{html}");
        assert!(html.contains("seat-a") && html.contains("50%"), "{html}");
        assert!(html.contains("30-minute buckets") && html.contains("48 h"), "{html}");
        // What waits to land: the waiting tip only, not the one already on main.
        assert!(html.contains("abc123def456") && html.contains("a tip waiting"), "{html}");
        assert!(!html.contains("already on main"), "{html}");
        // Links to node history.
        assert!(html.contains(crate::node_history::PATH), "{html}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_document_or_board_is_unknown_never_empty() {
        let board = board_with_gates_and_queue();
        let missing = build(&board, Some(Path::new("/nonexistent-journal")));
        assert!(missing.sources.iter().all(|s| s.why.as_deref().is_some_and(|w| w.contains("/nonexistent-journal"))));
        let html = draw(&missing);
        assert!(html.contains("UNKNOWN") && html.contains("/nonexistent-journal"), "{html}");
        // A board that did not read: everything UNKNOWN with the board's why.
        let bad = PageData::unknown(SourceReport::unknown("release board", Path::new("<current>"), true, "board file missing"));
        let data = build(&bad, None);
        let html = draw(&data);
        assert!(html.contains("UNKNOWN") && html.contains("board file missing"), "{html}");
    }
}