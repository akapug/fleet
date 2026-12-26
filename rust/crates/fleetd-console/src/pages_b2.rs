//! Dispatcher and shared owner-door helpers for Batch 2 console pages (`plan`, `projects`, `pulse`, `quota`, `roster`, `seats`, `sensors`, `sessions`, `settings`, `signing`, `slice`, `team`, `trace`, `whispers`, `work`).

use crate::backing::PageData;
use crate::render::esc;
use serde_json::{Map, Value};

pub(crate) fn draw(page_key: &str, data: &PageData, door: Option<&str>, query: &Map<String, Value>, work_default: &str) -> Option<String> {
    match page_key {
        "sensors" => Some(crate::pages_sensors_util::draw_sensors(data, query)),
        "roster" | "team" | "seats" | "trace" => Some(crate::pages_people_trace::draw(page_key, data, door, query)),
        // The "Who can take it" tab reads its own source, so it stands when the task list does not.
        "work" if data.state != "unknown" || data.facts.contains_key("plan") => Some(crate::work_page::draw(data, door, query, work_default)),
        "capacity" if data.state != "unknown" => Some(crate::capacity_page::draw(data, door, query)),
        // The list of changes to take out reads by itself, so tab Now draws it when the task list does not.
        "work" => {
            let list = if matches!(qv(query, "tab"), "" | "now") { crate::veto::draw_section(&data.facts, door) } else { String::new() };
            Some(crate::look_supply::unread_page(page_key, "/work", &list, data, query))
        }
        "capacity" => Some(crate::look_supply::unread_page(page_key, "/capacity", "", data, query)),
        "projects" | "pulse" => Some(crate::pages_ops_supply::draw(page_key, data, door, query)),
        "settings" | "slice" | "whispers" => Some(crate::pages_tail::draw(page_key, data, door, query)),
        _ => None,
    }
}

/// What a page says in the place of its write controls when the reader has no door: not signed in, or on another machine.
pub(crate) const READS_ONLY: &str = "This page only reads until you sign in: press Request approval where a page shows it, or run <code>fleet door</code> on the computer fleet runs on.";

/// A write control: a link onto the owner door's own origin, or nothing when the reader has no door.
/// The link that opens one of the owner's forms (crate::owner_forms), where he may press it.
pub(crate) fn form_link(door: Option<&str>, key: &str, value: &str, label: &str) -> String {
    door.map_or_else(String::new, |_| format!(r#" <a class="pill" href="{}">{}</a>"#, esc(&crate::owner_forms::href(key, value)), esc(label)))
}

pub(crate) fn qenc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { o.push(b as char); } else { o.push_str(&format!("%{b:02X}")); }
    }
    o
}

pub(crate) fn unknown_panel(key: &str, title: &str, data: &PageData) -> String {
    let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
    format!(r#"<section class="panel" data-view="{}"><h1>{} <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}</p></section>"#, esc(key), esc(title), esc(why))
}

pub(crate) fn same_cli(cmds: &[&str]) -> String {
    format!(r#"<p class="same cli">Same facts from the CLI: {}</p>"#, cmds.iter().map(|c| format!("<code>{}</code>", esc(c))).collect::<Vec<_>>().join(", "))
}

pub(crate) use fleetd_infra::time::now_epoch;

/// The Nodes queue count as the pages draw it: fab's count when the queue read ("38 queued"), "queued unknown" when
/// it did not, and the scope said when the count is only the readable rows (an older fab with no placement counts). A
/// rows-only count without its scope reads as the whole queue, which is what "1 queued" over 38 waiting was.
///
/// A count is a number, or an explicit list (its length): `queued: []` is a read with nothing waiting, 0 within the
/// scope (estate_readers::queue_from_capacity), while an ABSENT or malformed `queued` is unknown, never 0.
pub(crate) fn queue_count_words(queue: &Value) -> String {
    match queue["state"].as_str() {
        Some("ok") => match queue.get("queued").and_then(|q| q.as_u64().or_else(|| q.as_array().map(|a| a.len() as u64))) {
            Some(c) => match queue.get("scope").and_then(Value::as_str) {
                Some(scope) if scope != "all" => format!("{c} queued ({scope} rows only)"),
                _ => format!("{c} queued"),
            },
            None => "queued unknown".to_owned(),
        },
        _ => "queued unknown".to_owned(),
    }
}
pub(crate) fn sopt<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) }
pub(crate) fn sv<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(Value::as_str).unwrap_or("") }
pub(crate) fn sv_any<'a>(v: &'a Value, keys: &[&str]) -> &'a str { keys.iter().find_map(|&k| sopt(v, k)).unwrap_or("") }
pub(crate) fn qopt<'a>(q: &'a Map<String, Value>, k: &str) -> Option<&'a str> { q.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) }
pub(crate) fn qv<'a>(q: &'a Map<String, Value>, k: &str) -> &'a str { q.get(k).and_then(Value::as_str).unwrap_or("") }
pub(crate) fn bopt(v: &Value, k: &str) -> bool { v.get(k).and_then(Value::as_bool) == Some(true) }
pub(crate) fn uopt(v: &Value, k: &str) -> Option<u64> { v.get(k).and_then(Value::as_u64) }
pub(crate) fn fopt(v: &Value, k: &str) -> Option<f64> { v.get(k).and_then(Value::as_f64) }
pub(crate) fn arr_field<'a>(v: &'a Value, k: &str) -> &'a [Value] { v.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) }

pub(crate) fn val_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(a) => a.iter().map(val_str).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", "),
        Value::Object(_) => v.to_string(),
    }
}

pub(crate) fn kept_query(query: &Map<String, Value>, drop: &[&str]) -> String {
    let mut parts: Vec<String> = query.iter()
        .filter(|(k, _)| !matches!(k.as_str(), "tab" | "format") && !drop.contains(&k.as_str()))
        .filter_map(|(k, v)| { let s = val_str(v); (!s.is_empty()).then(|| format!("{}={}", qenc(k), qenc(&s))) })
        .collect();
    parts.sort();
    parts.join("&")
}

/// `rows` is every row the window reads: on a page that shows only the first of them, the count is the first, not the whole.
pub(crate) fn row_window_first<'a, T>(rows: &'a [T], query: &Map<String, Value>, key: &str, path: &str, size: usize) -> (&'a [T], String) {
    window(rows, query, key, path, size, "the first ")
}

pub(crate) fn row_window<'a, T>(rows: &'a [T], query: &Map<String, Value>, key: &str, path: &str, size: usize) -> (&'a [T], String) {
    window(rows, query, key, path, size, "")
}

fn window<'a, T>(rows: &'a [T], query: &Map<String, Value>, key: &str, path: &str, size: usize, first: &str) -> (&'a [T], String) {
    if rows.len() <= size || size == 0 { return (rows, String::new()); }
    let last_p = (rows.len() - 1) / size;
    let page = qv(query, key).parse::<usize>().unwrap_or(0).min(last_p);
    let (start, end) = (page * size, ((page + 1) * size).min(rows.len()));
    let links: Vec<String> = [("Previous", page.checked_sub(1)), ("Next", (page < last_p).then_some(page + 1))].into_iter().filter_map(|(lbl, num)| {
        let n = num?;
        let mut qs: Vec<String> = query.iter().filter(|(k, _)| k.as_str() != "format" && k.as_str() != key)
            .filter_map(|(k, v)| { let s = val_str(v); (!s.is_empty()).then(|| format!("{}={}", qenc(k), qenc(&s))) }).collect();
        qs.push(format!("{}={n}", qenc(key)));
        Some(format!(r#"<a href="{}?{}">{lbl}</a>"#, esc(path), esc(&qs.join("&"))))
    }).collect();
    (&rows[start..end], format!(r#"<p class="sub pager">Rows {}-{end} of {first}{}. {}</p>"#, start + 1, rows.len(), links.join(" | ")))
}

#[cfg(test)]
mod tests {
    use super::{queue_count_words, row_window};
    use serde_json::{json, Map};

    /// The one queue formatter: a count is a count (number, or an explicit list, which is its length), an absent or
    /// malformed one is unknown, and a rows-only count says its scope. An explicit `[]` is a read of 0, not unknown.
    #[test]
    fn queue_count_words_reads_a_count_and_distinguishes_absent_from_empty() {
        assert_eq!(queue_count_words(&json!({"state": "ok", "queued": 38, "scope": "all"})), "38 queued");
        assert_eq!(queue_count_words(&json!({"state": "ok", "queued": 0, "scope": "all"})), "0 queued");
        assert_eq!(queue_count_words(&json!({"state": "ok", "queued": 2, "scope": "granted"})), "2 queued (granted rows only)");
        assert_eq!(queue_count_words(&json!({"state": "ok", "queued": [], "scope": "granted"})), "0 queued (granted rows only)", "an explicit empty list is a read of 0 within its scope");
        assert_eq!(queue_count_words(&json!({"state": "ok"})), "queued unknown", "an absent count is unknown, never 0");
        assert_eq!(queue_count_words(&json!({"state": "ok", "queued": {"job_1": 1}})), "queued unknown", "a malformed count is unknown, never 0");
        assert_eq!(queue_count_words(&json!({"state": "UNKNOWN", "why": "no fab"})), "queued unknown");
        assert_eq!(queue_count_words(&json!(null)), "queued unknown");
    }

    #[test]
    fn row_window_escapes_path_in_pagination_href() {
        let rows = [json!(1), json!(2), json!(3)];
        let mut query = Map::new();
        query.insert("page".into(), json!("1"));
        let (shown, nav) = row_window(&rows, &query, "page", r#"/x" onclick="alert(1)"#, 1);
        assert_eq!(shown.len(), 1);
        assert!(
            !nav.contains(r#"onclick="alert(1)""#),
            "row_window must escape quotes in path attribute: {nav}"
        );
        assert!(
            nav.contains(r#"href="/x&quot; onclick=&quot;alert(1)?page=0""#),
            "row_window must HTML-escape path inside href: {nav}"
        );
    }
}
