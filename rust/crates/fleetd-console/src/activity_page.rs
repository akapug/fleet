
use crate::backing::{PageData, SourceReport};
use crate::render::esc;
use fleetd_infra::fs::read_no_follow;
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub const PATH: &str = "/activity";

pub static PAGE: crate::registry::Page = crate::registry::Page {
    key: "activity",
    path: PATH,
    title: "Progress board",
    group: "Experimental",
    state: "experimental",
    cli: "this page with ?format=json; the release board's host file names its sources, and the seat activity graph reads the journal's activity.json",
    reader: "console_board.read + activity_page.enrich",
    source: crate::registry::SourceKind::Activity,
    supports_stream: false,
    parts: &[],
};
/// The document beside the board's journal (activity.py writes it next to itself, HERE = its own directory).
const DOC_FILE: &str = "activity.json";
const DOC_CAP: u64 = 8 << 20;
/// Rows drawn per table; more seats than this read "…and N more" instead of silently dropping.
pub(crate) const ROWS_MAX: usize = 24;
const TICK_EVERY: usize = 6;

/// The activity document's path: the board's journal, when the host file names one.
pub fn doc_path(journal: Option<&Path>) -> Option<PathBuf> {
    journal.map(|j| j.join(DOC_FILE))
}

/// Add the seat activity graph to the board's own reading: `board` is the /progress reading (crate::console_board::
/// ConsoleBoard::read), `journal` is the host file's journal, when it names one. The board's facts stay as they are
/// (the gates the board draws and the built queue it draws come from them); only the activity document is added here,
/// and every missing source is UNKNOWN with its why.
pub fn enrich(board: &PageData, journal: Option<&Path>) -> PageData {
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
    let graph_source = match (&activity_why, board_ok) {
        (Some(why), _) => SourceReport::unknown("seat activity graph", &path, true, why.clone()),
        (None, true) => SourceReport::ready("seat activity graph", &path, true, 0),
        (None, false) => SourceReport::unknown("seat activity graph", &path, true, board_why.clone()),
    };
    // The board's own sources come first (the host file the reading read), then the seat activity graph's report.
    let mut sources = board.sources.clone();
    sources.push(graph_source);
    PageData { state: board.state.clone(), sources, facts }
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

/// Compose the seat activity graph and the per-ticket land queue onto the one page.
pub fn compose(data: &PageData) -> String {
    // Composed onto the one page: the seat activity graph, after the page's own gates table and the per-ticket land
    // queue ("What waits to land", the finished code waiting) that crate::console_board::draw already draws. This
    // composes NO gates and NO land table of its own — the duplicates the two old pages carried.
    let f = &data.facts;
    let act = f.get("activity").cloned().unwrap_or(Value::Null);
    activity_html(&act)
}

// The gates are drawn ONCE by the one page's own board reading (crate::console_board::draw); this module composes no
// gates table of its own, so the old duplicate gates_html is gone.

pub fn activity_html(act: &Value) -> String {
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
    let left_i = left.round() as i64;
    let pw_i = pw.round() as i64;
    let base_y = (top + ph).round() as i64;
    let mut grid_d = String::new();
    let mut grid_labels = String::new();
    let mut g = 0i64;
    while g <= ymax {
        let yg = y(g as f64).round() as i64;
        let _ = write!(grid_d, "M{left_i} {yg}h{pw_i}");
        let _ = write!(grid_labels, "<text y=\"{}\">{g}</text>", yg + 4);
        g += step;
    }
    let _ = write!(
        svg,
        "<path class=\"grid\" fill=\"none\" d=\"{grid_d}\"/><g text-anchor=\"end\" transform=\"translate({} 0)\">{grid_labels}</g>",
        left_i - 6
    );
    let zone = fleetd_infra::time::Zone::local();
    let mut paths: Vec<String> = vec![String::new(); stack.len()];
    let mut base_d = format!("M{left_i} {base_y}h{pw_i}");
    let mut tick_labels = String::new();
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
            let _ = write!(paths[ci], "M{rx} {ry}v{rh}");
            acc += v;
        }
        if i % TICK_EVERY == 0 {
            let xi = x.round() as i64;
            let _ = write!(base_d, "M{xi} {base_y}v5");
            let label = bucket_label(doc, &zone, i);
            let _ = write!(tick_labels, "<text x=\"{xi}\">{}</text>", esc(&label));
        }
    }
    if paths.iter().any(|d| !d.is_empty()) {
        // Each bar segment is a vertical stroke of width `rw` shifted by `rw/2` (SVG default stroke-linecap="butt"),
        // producing the exact same [rx, rx+rw] x [ry, ry+rh] rectangle as `M{rx} {ry}h{rw}v{rh}h-{rw}z` in ~60% of the bytes.
        let half = if rw % 2 == 0 {
            format!("{}", rw / 2)
        } else {
            format!("{}.5", rw / 2)
        };
        let _ = write!(svg, "<g fill=\"none\" stroke-width=\"{rw}\" transform=\"translate({half} 0)\">");
        for (ci, d) in paths.into_iter().enumerate() {
            if !d.is_empty() {
                let _ = write!(svg, "<path stroke=\"{}\" d=\"{d}\"/>", color(ci, cats_n));
            }
        }
        svg.push_str("</g>");
    }
    let _ = write!(
        svg,
        "<path class=\"base\" fill=\"none\" d=\"{base_d}\"/><g text-anchor=\"middle\" transform=\"translate(0 {})\">{tick_labels}</g></svg>",
        base_y + 18
    );
    format!("<div class=\"act-chart\">{svg}</div>")
}

fn bucket_label(doc: &Value, zone: &fleetd_infra::time::Zone, i: usize) -> String {
    let epoch = doc.pointer(&format!("/buckets/{i}")).and_then(Value::as_i64).unwrap_or(0);
    crate::console_board::local_time(zone, epoch)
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
            "<tr><td>{}{}</td><td data-l=\"posts\">{}</td><td data-l=\"present\">{}</td>",
            esc(s.get("seat").and_then(Value::as_str).unwrap_or("?")),
            esc(live),
            esc(&s.get("posts").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_else(|| "?".into())),
            esc(&s.get("buckets_present").and_then(Value::as_i64).map(|n| n.to_string()).unwrap_or_else(|| "?".into()))
        );
        let share = s.get("share").cloned().unwrap_or(Value::Null);
        // The share columns keep their label in the <th> row only: nine category names repeated across every seat
        // row cost the page its byte budget (console_overweight_cure), and the legend above already names each
        // category by its colour. Seat, Posts and Present — the three the row is read by — stay labelled in-cell.
        for c in &cats {
            let key = c.get("key").and_then(Value::as_str).unwrap_or("");
            row.push_str(&format!("<td>{}</td>", esc(&pct(share.pointer(&format!("/{key}"))))));
        }
        body.push_str(&row);
        body.push_str("</tr>");
    }
    let more = seats.len().saturating_sub(ROWS_MAX);
    let tail = if more > 0 { format!("<p class=\"sub\">…and {more} more seats (the whole share table reads ?format=json).</p>") } else { String::new() };
    // The heading says what the table is; the <th> row says which column is which, so the heading names the subject
    // only (the page's own byte budget, console_overweight_cure).
    format!("<h3>Share per seat</h3><div class=\"scroll\"><table>{head}{body}</table></div>{tail}")
}

pub fn land_html(queue: &Value) -> String {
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
            "<tr><td data-l=\"Tip\"><code>{}</code></td><td data-l=\"Subject\">{}</td><td data-l=\"Waited\">{}</td><td data-l=\"Priority\">{}</td><td data-l=\"Receipt\"><span class=\"pill {cls}\">{}</span></td><td data-l=\"State\">{}</td></tr>",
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

    /// The one page as the console draws it: the board's reading (gates, what waits to land, node history) then the
    /// seat activity graph composed beside it (crate::activity_page::compose). This is what http.rs renders for
    /// /progress, its retired alias and /activity, so the unit tests measure the same page the operator opens.
    fn one_page(data: &PageData) -> String {
        let mut html = crate::console_board::draw(data);
        html.push_str(&compose(data));
        html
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
        let data = enrich(&board, Some(&dir));
        let html = one_page(&data);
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
        let data = enrich(&board, Some(&dir));
        let html = one_page(&data);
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
        let data = enrich(&board, Some(&dir));
        assert_eq!(data.state, "ok");
        // The one page: the gates ONCE (the board's own reading), the graph, and what waits to land.
        let html = one_page(&data);
        assert_eq!(html.matches("land keeps main green").count(), 1, "the gates draw once: {html}");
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
        let missing = enrich(&board, Some(Path::new("/nonexistent-journal")));
        // The seat activity graph reads as UNKNOWN with its why; the board's own reading still reads.
        let graph = missing.sources.iter().find(|s| s.why.as_deref().is_some_and(|w| w.contains("/nonexistent-journal")));
        assert!(graph.is_some(), "the activity graph source must name the missing journal: {:?}", missing.sources);
        let html = one_page(&missing);
        assert!(html.contains("UNKNOWN") && html.contains("/nonexistent-journal"), "{html}");
        // A board that did not read: the activity graph reads UNKNOWN with the board's why, and the sections read so.
        let bad = PageData::unknown(SourceReport::unknown("release board", Path::new("<current>"), true, "board file missing"));
        let data = enrich(&bad, None);
        let html = one_page(&data);
        assert!(html.contains("UNKNOWN") && html.contains("board file missing"), "{html}");
    }

    #[test]
    fn chart_uses_compact_stroked_bars_and_grouped_axes_at_live_scale() {
        let bucket_end = 1_797_717_600i64;
        let buckets: Vec<i64> = (0..96).map(|i| bucket_end - (95 - i) * 1800).collect();
        let cats: Vec<Value> = (0..9)
            .map(|i| json!({"key": format!("c{i}"), "label": format!("category {i}")}))
            .collect();
        let mut stack = serde_json::Map::new();
        for ci in 0..9 {
            let vals: Vec<i64> = (0..96).map(|bi| if (bi + ci) % 4 == 0 { 0 } else { ((bi + ci) % 5 + 1) as i64 }).collect();
            stack.insert(format!("c{ci}"), Value::from(vals));
        }
        let doc = json!({"buckets": buckets, "categories": cats, "stack": stack});
        let html = chart(&doc);
        assert!(html.contains("<g fill=\"none\" stroke-width=\"11\" transform=\"translate(5.5 0)\">"), "{html}");
        assert_eq!(html.matches("class=\"grid\"").count(), 1, "grid lines share one path: {html}");
        assert_eq!(html.matches("class=\"base\"").count(), 1, "baseline and ticks share one path: {html}");
        assert_eq!(html.matches("text-anchor=\"end\"").count(), 1, "grid labels share one group: {html}");
        assert_eq!(html.matches("text-anchor=\"middle\"").count(), 1, "tick labels share one group: {html}");
        assert!(!html.contains("<line "), "no per-line elements: {html}");
        assert!(
            html.len() < 9_500,
            "96-bucket 9-category SVG should stay compact (<9500 B), got {} B",
            html.len()
        );
    }
}