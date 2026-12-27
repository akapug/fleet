//! HTML renderers for five console pages (`sessions`, `settings`,
//! `signing`, `slice`, `whispers`) with `"read X ago"` `<h1>` headings.
//!
//! Pure renderers over `PageData`: zero filesystem reads, HTML escaping via `render::escape_into`,
//! honest `UNKNOWN` when backing data is absent/unread, and owner write controls only on `door`.

use crate::backing::PageData;
use crate::pages_b2::{arr_field, bopt, kept_query, now_epoch as now_f64, qenc, qv, row_window, row_window_first, same_cli, sv, sv_any, unknown_panel, val_str as val_text};
use crate::render::{ago_words, esc};
use crate::settings::{WINDOW_LENGTHS, WINDOW_TTL};
use crate::{look, look_feed, navplan, signed};
use fleetd_infra::time::{UtcTimestamp, Zone};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const DUTY_KEYS: &[&str] = &["seatconfig.auto_compact_enabled"];
const HTML_ROWS_SHOWN: usize = 20;
const SETTINGS_ROWS_SHOWN: usize = 200;
const SETTINGS_PAGE_SIZE: usize = 12;
const FEED_SHOWN: usize = 8;
const RULES_SHOWN: usize = 8;
const LOG_SHOWN: usize = 6;
/// How the notary says that this install asks no other box to hold a copy (fleetd-front notary/witness.rs).
const NO_WITNESS: &str = "no witness is read";
const JOBS_SHOWN: usize = 5;

const SELF_STRENGTH: &str = "self-signed only: the box's owner could have rewritten this";
const SIGNED_STRENGTH: &str = "unaltered and from this box";
const NO_RECORD: &str = "no record";
const NOT_YET: &str = "not recorded yet";
/// A value whose source did not give it. Never drawn as 0: a 0 is a thing somebody counted.
const NOT_READ: &str = "not read";
const SIGNING_LIMIT: &str = "A signature shows that a record was not altered after it was written. It does not show that the work was right, safe or approved.";
const LIMITS: &[&str] = &[
    "A record says what one box saw and that the record is still as it was written. It does not say the work was right, harmless or approved.",
    "A seat's record of its tool calls holds what a model asked to run and what came back to it; what a command then did on the machine is the machine's own record (a job's), which names its job id.",
    "A record counts for someone outside only from the moment someone else first held a piece of it. Today every copy another box holds belongs to the same owner as the box it watches, and every seat runs as the same login, so these records show nothing yet to an outsider.",
];
const NOTE_COLUMNS: &[(&str, &str)] = &[
    ("note", "Note"), ("fired", "Fired"), ("seats", "Seats"), ("budget", "Held: budget"), ("cap", "Held: cap"),
    ("cooled", "Held: cooled"), ("matched", "Followed"), ("not_matched", "Not followed"), ("unknown", "Unknown"),
];
const HELD_KINDS: &[&str] = &["budget", "cap", "cooled"];
pub(crate) const WHISPERS_TABS: [(&str, &str); 4] = [
    ("now", "Now"), ("notes", "Notes"), ("agents", "Agents"), ("turns", "Turns"),
];

pub(crate) fn draw(page_key: &str, data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let title = match page_key {
        "settings" => "Settings",
        "slice" => "Slice", "whispers" => "Whispers", _ => page_key,
    };
    if data.state == "unknown" {
        let mut out = unknown_panel(page_key, title, data);
        // A list that does not read (no settings file yet) takes away none of the keys he may set.
        let asked = qv(query, "setting");
        if page_key == "settings" && door.is_some() && !asked.is_empty() { out.push_str(&unlisted_setting(door, asked)); }
        return out;
    }
    let body = match page_key {
        "settings" => draw_settings(data, door, query),
        "slice" => draw_slice(data),
        "whispers" => draw_whispers(data, door, query),
        _ => String::new(),
    };
    format!(r#"<section class="panel" data-view="{}">{body}</section>"#, esc(page_key))
}

/// The address of `/sessions` with its tray cut to `max` sessions (`console.tray_max`), each once. The page and the form that
/// opens the tray both read this one, so a press opens exactly what the page lists.
pub(crate) fn tray_cut(query: &Map<String, Value>, max: usize) -> Map<String, Value> {
    let mut held: Vec<&str> = Vec::new();
    for sid in qv(query, "tray").split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if held.len() < max && !held.contains(&sid) { held.push(sid); }
    }
    let mut cut = query.clone();
    if held.is_empty() { cut.remove("tray"); } else { cut.insert("tray".into(), held.join(",").into()); }
    cut
}

/// `/sessions`, asked for with `tray_cut`'s address.
pub(crate) fn draw_sessions_page(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    if data.state == "unknown" {
        return unknown_panel("sessions", "Sessions", data);
    }
    let body = draw_sessions(data, door, query);
    format!(r#"<section class="panel" data-view="sessions">{body}</section>"#)
}

fn stamp_epoch(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok().or_else(|| UtcTimestamp::parse_iso_utc(s.trim()).map(UtcTimestamp::as_unix_f64)),
        _ => None,
    }
}

/// Nothing adds to the rule records any more; once the newest entry is a month old the list is not drawn.
fn rules_dead(chain: Option<&Value>, now: f64) -> bool {
    chain.and_then(|c| c.get("newest")).and_then(stamp_epoch).is_some_and(|at| now - at > 30.0 * 86_400.0)
}
fn page_age_s(data: &PageData, extra: Option<&Value>) -> Option<i64> {
    let read = |v: &Value| -> Option<Option<i64>> {
        if let Some(a) = v.get("age_s") { return Some(a.as_f64().map(|n| n.max(0.0) as i64)); }
        v.get("read_at").and_then(stamp_epoch).map(|ep| Some((now_f64() - ep).max(0.0) as i64))
    };
    if let Some(got) = extra.and_then(read) { return got; }
    if let Some(a) = data.facts.get("age_s") { return a.as_f64().map(|n| n.max(0.0) as i64); }
    if let Some(ep) = data.facts.get("read_at").and_then(stamp_epoch) { return Some((now_f64() - ep).max(0.0) as i64); }
    if let Some(got) = data.facts.get("document").and_then(read) { return got; }
    Some(0)
}
fn size_words(n: u64) -> String {
    let f = n as f64;
    if n >= (1 << 30) { format!("{:.1} GB", f / (1u64 << 30) as f64) }
    else if n >= (1 << 20) { format!("{:.1} MB", f / (1u64 << 20) as f64) }
    else if n >= (1 << 10) { format!("{:.1} KB", f / (1u64 << 10) as f64) }
    else { format!("{n} B") }
}
fn count_commas(n: u64) -> String {
    let s = n.to_string();
    let mut o = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) { o.push(','); }
        o.push(ch);
    }
    o
}
fn clip(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap { s.to_owned() } else { format!("{} ...", s.chars().take(cap).collect::<String>().trim_end()) }
}
fn short_json(v: &Value, cap: usize) -> String {
    let t = serde_json::to_string(v).unwrap_or_else(|_| "null".into());
    if t.chars().count() <= cap { t } else { format!("{} ...", t.chars().take(cap).collect::<String>()) }
}
fn u64_val(v: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|&k| v.get(k).and_then(|x| x.as_u64().or_else(|| x.as_i64().and_then(|i| u64::try_from(i).ok())).or_else(|| x.as_str().and_then(|s| s.parse().ok()))))
}
/// A count as the page says it: the number somebody read, or that nobody did.
fn count_words(v: &Value, key: &str) -> String { u64_val(v, &[key]).map_or_else(|| NOT_READ.into(), count_commas) }
fn len_words(v: &Value, key: &str) -> String { v.get(key).and_then(Value::as_array).map_or_else(|| NOT_READ.into(), |a| count_commas(a.len() as u64)) }
fn doc_array<'a>(data: &'a PageData, keys: &[&str]) -> &'a [Value] {
    if let Some(doc) = data.facts.get("document") {
        if let Some(arr) = doc.as_array() { return arr; }
        for &k in keys { if let Some(arr) = doc.get(k).and_then(Value::as_array) { return arr; } }
    }
    for &k in keys { if let Some(arr) = data.facts.get(k).and_then(Value::as_array) { return arr; } }
    &[]
}
fn rows_slice(data: &PageData) -> &[Value] { data.facts.get("rows").and_then(Value::as_array).map_or(&[], Vec::as_slice) }

// -- 1. sessions ------------------------------------------------------------------------------

fn tray_href(ids: &[String], q: &str, all: bool, synthetic: bool) -> String {
    let mut p = Vec::new();
    if !ids.is_empty() { p.push(format!("tray={}", ids.iter().map(|i| qenc(i)).collect::<Vec<_>>().join(","))); }
    if !q.is_empty() { p.push(format!("q={}", qenc(q))); }
    if all { p.push("all=1".into()); }
    if synthetic { p.push("synthetic=1".into()); }
    if p.is_empty() { "/sessions".into() } else { format!("/sessions?{}", p.join("&")) }
}

fn draw_sessions(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let doc_state = sv(doc, "state");
    if !doc_state.is_empty() && doc_state != "ok" {
        let why = sv_any(doc, &["why", "error"]);
        return format!(r#"<h1>Sessions</h1><p class="notice warn">The session catalog could not be read: {}. Nothing is known about the sessions until it answers.</p>{}"#, esc(if why.is_empty() { doc_state } else { why }), same_cli(&["fleet sessions"]));
    }
    let all_rows = doc_array(data, &["sessions", "rows"]);
    let (q, all, synthetic) = (qv(query, "q"), qv(query, "all") == "1", qv(query, "synthetic") == "1");
    let needle = q.to_ascii_lowercase();
    let held: Vec<String> = qv(query, "tray").split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    let listed: Vec<&Value> = all_rows.iter().filter(|r| synthetic || !bopt(r, "synthetic")).collect();
    let synthetic_hidden = if synthetic { 0 } else { all_rows.len().saturating_sub(listed.len()) };
    let mut matching: Vec<&Value> = listed.iter().copied().filter(|r| needle.is_empty() || ["title", "cwd", "project", "id", "session", "harness"].iter().any(|&k| r.get(k).map(val_text).is_some_and(|s| s.to_ascii_lowercase().contains(&needle)))).collect();
    let row_ts = |r: &Value| r.get("updated_at").or_else(|| r.get("updated")).or_else(|| r.get("ts")).and_then(stamp_epoch);
    matching.sort_by(|a, b| match (row_ts(a), row_ts(b)) {
        (Some(ta), Some(tb)) => tb.total_cmp(&ta),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }.then_with(|| sv_any(a, &["id", "session"]).cmp(sv_any(b, &["id", "session"]))));
    let mut hmap: BTreeMap<String, usize> = BTreeMap::new();
    for r in &listed { let h = sv(r, "harness"); *hmap.entry(if h.is_empty() { "?".into() } else { h.to_owned() }).or_insert(0) += 1; }
    let mut h_list: Vec<(String, usize)> = hmap.into_iter().collect();
    h_list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let now = now_f64();
    let visitor = crate::signed::withheld(data);
    let (shown, nav) = row_window(&matching, query, "page", "/sessions", HTML_ROWS_SHOWN);
    let (mut rows_html, mut unsized_rows) = (String::new(), false);
    for r in shown {
        let (sid, cwd, proj, harness) = (sv_any(r, &["id", "session"]), sv(r, "cwd"), sv(r, "project"), sv(r, "harness"));
        let title = match sv(r, "title") { "" => "(untitled)", t => t };
        let ago = r.get("updated_at").or_else(|| r.get("updated")).or_else(|| r.get("ts")).and_then(stamp_epoch).map_or_else(|| "?".into(), |at| ago_words((now - at) as i64));
        let bytes = u64_val(r, &["bytes", "size_bytes"]);
        let size = u64_val(r, &["messages", "message_count"]).map_or_else(
            || match sv(r, "size") { "" => bytes.map_or_else(|| "not read".into(), size_words), s => s.to_owned() },
            |m| format!("{m} messages, {}", bytes.map_or_else(|| "?".into(), size_words)),
        );
        unsized_rows |= !visitor && size == "not read";
        let add = if sid.is_empty() { String::new() } else if held.iter().any(|x| x == sid) { r#"<span class="pill ok">picked</span>"#.into() } else if visitor { String::new() } else {
            let mut next = held.clone(); next.push(sid.to_owned());
            let mut btn = format!(r#"<a class="pill" href="{}">get resume line</a>"#, esc(&tray_href(&next, q, all, synthetic)));
            if door.is_some() && matches!(harness, "claude" | "codex") {
                btn.push_str(&format!(r#" <a class="pill" href="{}">move or shrink</a>"#, esc(&crate::owner_forms::href("session", sid))));
            }
            btn
        };
        let short_id: String = sid.chars().take(8).collect();
        let (picked, under) = if visitor { (add, String::new()) } else { (String::new(), format!("<td><details>{} <code>{}</code></details> {add}</td>", esc(&size), esc(&short_id))) };
        rows_html.push_str(&format!(
            r#"<tr><td>{}</td><td>{}{picked}<p class="sub">{}</p></td><td>{}</td><td>{}</td>{under}</tr>"#,
            esc(&ago), esc(title), esc(cwd), esc(if proj.is_empty() { "-" } else { proj }), esc(if harness.is_empty() { "not known" } else { harness })
        ));
    }

    let mut chips: String = h_list.iter().map(|(h, n)| format!(r#"<a class="pill" href="?q={}">{} {n}</a>"#, esc(&qenc(h)), esc(h))).collect();
    chips.push_str(&if all { r#"<a class="pill" href="/sessions">the newest only</a>"#.into() } else { format!(r#"<a class="pill" href="{}">every session</a>"#, esc(&tray_href(&held, q, true, synthetic))) });
    if synthetic { chips.push_str(&format!(r#"<a class="pill" href="{}">hide summarizer sessions</a>"#, esc(&tray_href(&held, q, all, false)))); }
    else if synthetic_hidden > 0 { chips.push_str(&format!(r#"<a class="pill" href="{}">{synthetic_hidden} summarizer sessions hidden: show them</a>"#, esc(&tray_href(&held, q, all, true)))); }

    let form = format!(
        r#"<form class="find">{}{}{}<input name="q" value="{}" placeholder="Find a session" aria-label="Find a session"></form>"#,
        if all { r#"<input type="hidden" name="all" value="1">"# } else { "" },
        if held.is_empty() { String::new() } else { format!(r#"<input type="hidden" name="tray" value="{}">"#, esc(&held.join(","))) },
        if synthetic { r#"<input type="hidden" name="synthetic" value="1">"# } else { "" }, esc(q)
    );
    let table = if rows_html.is_empty() { r#"<p class="sub">No sessions match.</p>"#.to_owned() } else { format!(r#"<div class="scroll"><table class="cols"><tr><th>Updated</th><th>Title</th><th>Project</th><th>Program</th>{}</tr>{rows_html}</table></div>{}{nav}"#, if visitor { "" } else { "<th>Session</th>" }, if unsized_rows { r#"<p class="sub">Size not read: no transcript file of that session can be read on this computer.</p>"# } else { "" }) };

    let panel = if held.is_empty() { String::new() } else {
        let cards: String = held.iter().enumerate().map(|(i, sid)| {
            let without: Vec<String> = held.iter().filter(|x| *x != sid).cloned().collect();
            let rm = tray_href(&without, q, all, synthetic);
            let (t, sub, cmd) = match all_rows.iter().find(|r| sv_any(r, &["id", "session"]) == sid) {
                Some(r) => (
                    match sv(r, "title") { "" => "(untitled)", s => s },
                    format!("{} {}", sv(r, "harness"), match sv(r, "cwd") { "" => sid.as_str(), c => c }),
                    format!(r#"<span class="cli"><p><code>fleet sessions resume {}</code></p></span>"#, esc(sid)),
                ),
                None => ("(not in the catalog now)", sid.clone(), r#"<p class="notice warn">This session is no longer in the catalog, so it has no resume line. Remove it or look under every session.</p>"#.into()),
            };
            format!(r#"<div class="node"><h3>{}. {} <a class="pill" href="{}">remove</a></h3><p class="sub">{}</p>{cmd}</div>"#, i + 1, esc(t), esc(&rm), esc(&sub))
        }).collect();
        let why = data.facts.get("no_door").and_then(Value::as_str).unwrap_or(crate::pages_b2::READS_ONLY);
        let go = door.map_or_else(
            || format!(r#"<p class="notice">{}<span class="cli"> Each line, with --go, opens its pane from a terminal.</span></p>"#, why),
            |_| String::new(), // its button stands above the page (crate::owner_forms::tray)
        );
        format!(r#"<h2>Picked sessions <small>{} session{} to resume together. Bookmark this page to keep the set. <a href="{}">Empty it</a></small></h2>{go}<div class="nodes">{cards}</div>"#, held.len(), if held.len() == 1 { "" } else { "s" }, esc(&tray_href(&[], q, all, synthetic)))
    };
    let scope = if all { "every session the catalog holds:" } else { "the newest" };
    let age = ago_words(page_age_s(data, None).unwrap_or(0));
    format!(
        r#"<h1>Sessions <small>{scope} {}, read {age} ago</small></h1>{panel}{form}<div class="chips">{chips}</div>{table}<p class="sub">One row per session. A session resumed in another folder keeps a transcript in each. A summarizer&#39;s session is hidden unless you show it.</p>{}"#,
        listed.len(), same_cli(&["fleet sessions", "fleet sessions resume ID"])
    )
}

// -- 2. settings ------------------------------------------------------------------------------

struct SettingRow { key: String, value: Value, source: String, doc: String }

fn collect_settings_from(val: &Value, out: &mut Vec<SettingRow>) {
    if let Some(arr) = val.as_array() {
        for r in arr {
            let k = sv_any(r, &["key", "name"]);
            if k.is_empty() { continue; }
            let src = sv(r, "source");
            out.push(SettingRow { key: k.to_owned(), value: r.get("value").cloned().unwrap_or_else(|| Value::from(signed::SIGN_IN)), source: if src.is_empty() { "default".into() } else { src.to_owned() }, doc: sv(r, "doc").to_owned() });
        }
    } else if let Some(obj) = val.as_object() {
        for (k, v) in obj {
            if !matches!(k.as_str(), "age_s" | "read_at" | "version" | "fab" | "fleet" | "products" | "settings" | "rows") {
                out.push(SettingRow { key: k.clone(), value: v.clone(), source: "fold".into(), doc: String::new() });
            }
        }
    }
}

fn extract_settings(doc: &Value, product: &str) -> Vec<SettingRow> {
    let mut rows = Vec::new();
    if let Some(sub) = doc.get("products").and_then(|p| p.get(product)).or_else(|| doc.get(product)) {
        collect_settings_from(sub, &mut rows);
        return rows;
    }
    if let Some(arr) = doc.get("settings").or_else(|| doc.get("rows")).and_then(Value::as_array) {
        if arr.iter().any(|r| r.get("product").is_some()) {
            let filt: Vec<Value> = arr.iter().filter(|r| { let p = sv(r, "product"); if p.is_empty() { product == "fleet" } else { p == product } }).cloned().collect();
            collect_settings_from(&Value::Array(filt), &mut rows);
        } else if product == "fleet" {
            collect_settings_from(&Value::Array(arr.clone()), &mut rows);
        }
        return rows;
    }
    if product == "fleet" { collect_settings_from(doc, &mut rows); }
    rows
}

struct SettingsView<'a> {
    product: &'a str,
    keys_n: u64,
    changed_n: u64,
    q: &'a str,
    matched_n: u64,
    shown: Vec<SettingRow>,
    prefixes: Vec<(String, u64)>,
    show_pauses: bool,
}

fn render_outward_allowed_cell(value: &Value, source: &str) -> Option<String> {
    let items = value.as_array()?;
    if items.is_empty() || !items.iter().all(Value::is_string) {
        return None;
    }
    let override_until = source
        .split("until ")
        .nth(1)
        .map(|s| s.split_whitespace().next().unwrap_or("").trim_end_matches(')'))
        .filter(|s| !s.is_empty());
    let now = now_f64();
    let mut lines = Vec::with_capacity(items.len());
    for item in items {
        let word = item.as_str().unwrap_or("");
        let (label, detail) = match word.split_once(':') {
            None => {
                let end = match override_until {
                    Some(u) => format!("push only, ends {u}"),
                    None => "push only, standing".to_owned(),
                };
                (word.to_owned(), end)
            }
            Some((act, rest)) => {
                let (head_tag, end_raw) = match rest.split_once('@') {
                    Some((h, e)) => (h, Some(e)),
                    None => (rest, None),
                };
                let (repo, tag_tail) = match head_tag.split_once('#') {
                    Some((r, t)) => (r, Some(t)),
                    None => (head_tag, None),
                };
                let (tag, commit_short, sums_short) = match tag_tail {
                    Some(t) => {
                        let mut parts = t.split(':');
                        let tag_name = parts.next().unwrap_or("");
                        let mut c = None;
                        let mut s = None;
                        for clause in parts {
                            if let Some(v) = clause.strip_prefix("commit=") {
                                c = Some(&v[..v.len().min(12)]);
                            } else if let Some(v) = clause.strip_prefix("sums=") {
                                s = Some(&v[..v.len().min(12)]);
                            }
                        }
                        (Some(tag_name), c, s)
                    }
                    None => (None, None, None),
                };
                let end_note = match end_raw {
                    Some(u) => match UtcTimestamp::parse_rfc3339(u) {
                        Some(ts) if now >= ts.as_unix_f64() => format!("expired {u}"),
                        Some(_) => format!("ends {u}"),
                        None => format!("invalid end {u}"),
                    },
                    None if act == "push" => match override_until {
                        Some(u) => format!("standing; override ends {u}"),
                        None => "standing".to_owned(),
                    },
                    None => "missing end".to_owned(),
                };
                let mut act_part = match tag {
                    Some(t) => format!("{act} #{t}"),
                    None => act.to_owned(),
                };
                if let Some(c) = commit_short {
                    act_part.push_str(&format!(" commit {c}"));
                }
                if let Some(s) = sums_short {
                    act_part.push_str(&format!(" sums {s}"));
                }
                (repo.to_owned(), format!("{act_part}, {end_note}"))
            }
        };
        lines.push(format!(
            "<code>{}</code> <span class=\"sub\">({})</span>",
            esc(&label),
            esc(&detail)
        ));
    }
    Some(lines.join("<br>"))
}

const BOOT_MODE_KEY: &str = "seats.boot_resume_mode";

/// The way to change one key: its form opens under it on this page, the list staying as it is (`q`, `page`).
fn setting_change(door: Option<&str>, key: &str, q: &str, page: &str) -> String {
    match door {
        None => String::new(),
        Some(_) if key == WINDOW_TTL => r##"<a class="pill" href="#window-life">change above</a>"##.to_owned(),
        Some(_) => match setting_grant(key) {
            Some(grant) => format!("<small>Changed by an agent that holds {}</small>", esc(&grant)),
            None => format!(r#"<a class="pill" href="{}">change</a>"#, esc(&crate::press::setting_href(key, q, page))),
        },
    }
}

pub(crate) fn window_life(ttl: u64, may: bool) -> String {
    let now = crate::render::window_span(ttl);
    let body = if may {
        let choices: String = WINDOW_LENGTHS.iter().map(|&n| {
            let word = if n == 0 { "until I sign out".to_owned() } else { crate::render::window_span(n) };
            format!(r#"<button name="value" value="{n}" aria-pressed="{}">{word}</button>"#, n == ttl)
        }).collect();
        format!(r#"{}<p class="sub">Now: <b>{now}</b>. A change counts for the next window you approve.</p>{choices}{}"#,
            crate::press::form("/api/owner/settings", "window-life", &serde_json::json!({"key": WINDOW_TTL, "because": "Chosen on the Settings page"})), crate::press::END)
    } else {
        format!(r#"<p class="sub">Now: <b>{now}</b>. To change it, open Settings on your phone or laptop, signed in.</p>"#)
    };
    format!(r#"<section id="window-life"><h2>How long an approved window on this computer can write</h2>{body}</section>"#)
}

/// The grant a key asks of its writer: one that steers who may do what is not set from a page.
fn setting_grant(key: &str) -> Option<String> {
    let cat = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
    let grant = cat.authority_of(cat.resolve_key(key)?)?.get("write")?;
    grant.as_str().map(str::to_owned)
}

/// A value as he types it: a list with commas when that reads back as the same list, anything else as it stands.
fn typed_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(words) if !words.is_empty() => {
            let plain = words.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            let same = !crate::owner_writes_b2::broken_list(&plain) && fleetd_store::settings::val::to_serde(&fleetd_store::settings::cli::parse_cli_value("words", &plain, false)) == *value;
            if same { plain } else { value.to_string() }
        }
        other => other.to_string(),
    }
}

/// The form that changes one key, under the key: a control that fits its kind holding the value it has now, what it ships
/// as, and one button. `back` is the list without the form.
fn setting_form(row: &SettingRow, back: &str) -> String {
    let cat = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
    let entry = cat.resolve_key(&row.key).and_then(|k| cat.entry(k)).map(fleetd_store::settings::val::to_serde).unwrap_or(Value::Null);
    let (now, limit) = (typed_value(&row.value), |k: &str| entry.get(k).filter(|v| v.is_number()).map_or_else(String::new, |v| format!(r#" {k}="{v}""#)));
    let options = |all: &[String]| -> String { all.iter().map(|o| format!(r#"<option value="{0}"{1}>{0}</option>"#, esc(o), if *o == now { " selected" } else { "" })).collect() };
    let control = match sv(&entry, "type") {
        "bool" => format!(r#"<select name="value">{}</select>"#, options(&["true".to_owned(), "false".to_owned()]).replace(">true<", ">on<").replace(">false<", ">off<")),
        "choice" => format!(r#"<select name="value">{}</select>"#, options(&arr_field(&entry, "choices").iter().map(val_text).collect::<Vec<_>>())),
        "int" => format!(r#"<input name="value" type="number" step="1"{}{} value="{}" required>"#, limit("min"), limit("max"), esc(&now)),
        "number" => format!(r#"<input name="value" type="number" step="any"{}{} value="{}" required>"#, limit("min"), limit("max"), esc(&now)),
        "words" | "ranks" => format!(r#"<textarea name="value" rows="3" autocapitalize="off" spellcheck="false">{}</textarea>"#, esc(&now)),
        _ => format!(r#"<input name="value" value="{}" autocapitalize="off" autocomplete="off">"#, esc(&now)),
    };
    let ships = entry.get("default").map_or_else(String::new, |d| if *d == row.value { " That is how it ships.".to_owned() } else { format!(" It ships as <code>{}</code>.", esc(&short_json(d, 160))) });
    let list = if sv(&entry, "type") == "words" { " Separate words with commas." } else { "" };
    let warn = if row.key == "console.lan_name" { r#"<p class="notice warn">Turn this on only on a network you trust: the page sends your sign-in over plain HTTP.</p>"# } else { "" };
    format!(
        r#"{SET_ROW}{}<p class="sub">Now <code>{}</code>.{ships}{list}</p>{warn}<label>New value{control}</label><label>Why<input name="because" data-else="Changed on the console" placeholder="Optional"></label><details><summary>Only for one project</summary><label>Project<input name="project" placeholder="Empty: everywhere" autocapitalize="off"></label></details><button>Save</button> <a href="{}">Close</a>{}</td></tr>"#,
        crate::press::form("/api/owner/settings", &format!("setting:{}", row.key), &serde_json::json!({"key": row.key})),
        esc(&short_json(&row.value, 160)), esc(back), crate::press::END,
    )
}

/// Where an open form begins; what the settings history offers goes in right after it (crate::http).
pub(crate) const SET_ROW: &str = r#"<tr id="set"><td colspan="4">"#;
/// How many earlier values of a key its form offers.
const EARLIER_SHOWN: usize = 3;
/// What an answer of its own to a trust page opens up, said beside the press that gives it.
const TRUST_OPENS: &str = "This opens up: fleet answers Yes itself on “Is this a folder you trust?” for any folder an agent starts in.";
const PERMIT_OPENS: &str = "It also answers a permission question itself.";

/// What putting `then` in the place of `now` changes, a line each, in words.
fn change_lines(key: &str, now: &Value, then: &Value) -> Vec<String> {
    let (Some(a), Some(b)) = (now.as_array(), then.as_array()) else {
        return vec![format!("Now <code>{}</code>, then <code>{}</code>.", esc(&short_json(now, 400)), esc(&short_json(then, 400)))];
    };
    let prompts = key == fleetd_seats::cliprompt::KEY;
    // A row of that key is a question and what fleet types at it; any other list is its words.
    let halves = |v: &Value| { let t = val_text(v); match t.rsplit_once("=>").filter(|_| prompts) { Some((q, k)) => (q.trim().to_owned(), k.trim().to_owned()), None => (t, String::new()) } };
    let (a, b): (Vec<_>, Vec<_>) = (a.iter().map(halves).collect(), b.iter().map(halves).collect());
    let does = |k: &str| if k.is_empty() { "fleet leaves it to a person".to_owned() } else { format!("fleet answers it itself with “{}”", esc(k.strip_prefix("option:").unwrap_or(k).trim())) };
    let mut out = Vec::new();
    for (q, k) in &b {
        match a.iter().find(|(had, _)| had == q) {
            Some((_, was)) if was != k => out.push(format!("“{}” Now {}. Then {}.", esc(q), does(was), does(k))),
            None if prompts => out.push(format!("“{}” is watched for again: {}.", esc(q), does(k))),
            None => out.push(format!("“{}” is in the list again.", esc(q))),
            _ => {}
        }
    }
    out.extend(a.iter().filter(|(q, _)| !b.iter().any(|(kept, _)| kept == q)).map(|(q, _)| format!("“{}” {}.", esc(q), if prompts { "is no longer watched for" } else { "leaves the list" })));
    if out.is_empty() { out.push("The same words in another order.".to_owned()); }
    out
}

/// When the value a source names ends by itself, None when it stays.
pub(crate) fn end_of(source: &str) -> Option<f64> {
    let at = source.split_once(" until ")?.1.split([' ', ')', ';', ',']).next()?;
    stamp_epoch(&Value::String(at.to_owned())).filter(|_| !source.contains(" expired"))
}

/// The earlier values of the key whose form is open, each with what putting it back changes and one press that writes it
/// exactly. His own last change comes first and is named Undo. `end`: when the value now ends by itself.
pub(crate) fn earlier_values(data: &PageData, key: &str, ledger: &std::path::Path, owner: &str, zone: &Zone, end: Option<f64>) -> String {
    let rows = data.facts.get("rows").and_then(Value::as_array);
    let Some(now) = rows.and_then(|all| all.iter().find(|r| sv(r, "key") == key)).and_then(|r| r.get("value").cloned())
        .or_else(|| extract_settings(data.facts.get("document").unwrap_or(&Value::Null), "fleet").into_iter().find(|r| r.key == key).map(|r| r.value)) else { return String::new() };
    let ends = end.map_or_else(String::new, |at| format!(r#"<p class="notice warn">This value ends {}, and the one before it comes back then. Any press here takes that end time away: what you save stays.</p>"#, look_feed::stamp(at, now_f64(), zone)));
    // A write that found no value of its own has none to put back.
    let mut changes = fleetd_store::settings::swings::changes_of(ledger, "fleet", key, None);
    changes.retain(|r| !r["change"][0].is_null());
    let mut offered: Vec<&Value> = Vec::new();
    let mut out = String::new();
    for (i, row) in changes.iter().rev().enumerate() {
        let was = &row["change"][0];
        if *was == now || offered.contains(&was) { continue; }
        offered.push(was);
        let when = look_feed::stamp(row.get("ts").and_then(stamp_epoch).unwrap_or(f64::NAN), now_f64(), zone);
        let undo = i == 0 && sv(row, "who") == owner;
        // The write before this one gave the value its end; a put-back writes the value alone.
        let had = changes.iter().rev().nth(i + 1).and_then(|r| r.get("until")).and_then(stamp_epoch).filter(|end| row.get("ts").and_then(stamp_epoch).is_some_and(|at| *end > at));
        let had = had.map_or_else(String::new, |end| format!(r#"<p class="sub">It was to end {}. {} does not bring that end time back: the value stays.</p>"#, look_feed::stamp(end, now_f64(), zone), if undo { "Undo" } else { "This" }));
        let press = if undo { format!("Undo: put it back as it was before {when}") } else { format!("Put it back as it was before {when}") };
        // Whether this value types an answer of fleet's own at a question with this word, where the value now does not.
        let gives = |word: &str| key == fleetd_seats::cliprompt::KEY && was.as_array().is_some_and(|all| all.iter().any(|w| { let t = val_text(w); t.to_ascii_lowercase().contains(word) && t.contains("=>") && !now.as_array().is_some_and(|n| n.contains(w)) }));
        let opens: Vec<&str> = [("trust", TRUST_OPENS), ("permission", PERMIT_OPENS)].into_iter().filter(|(word, _)| gives(word)).map(|(_, says)| says).collect();
        let opens = if opens.is_empty() { String::new() } else { format!(r#"<p class="notice warn">{}</p>"#, opens.join(" ")) };
        let lines: String = change_lines(key, &now, was).iter().map(|l| format!("<li>{l}</li>")).collect();
        let value = match was { Value::Array(_) | Value::Object(_) => Value::String(was.to_string()), other => other.clone() };
        let fixed = serde_json::json!({"key": key, "value": value, "because": format!("Put back as it was before {}", sv(row, "ts"))});
        out.push_str(&format!(r#"<details{}><summary>As it was before {when}</summary>{}<ul>{lines}</ul>{opens}{had}<button>{press}</button>{}</details>"#,
            if undo { " open" } else { "" }, crate::press::form("/api/owner/settings", &format!("back:{key}:{}", sv(row, "ts")), &fixed), crate::press::END));
        if offered.len() == EARLIER_SHOWN { break; }
    }
    if out.is_empty() { ends } else { format!(r#"{ends}<div class="earlier"><b>Put back an earlier value</b>{out}</div>"#) }
}

/// A key this page's list does not hold: the writer still takes a few of those, and says so when it does not.
fn unlisted_setting(door: Option<&str>, asked: &str) -> String {
    if door.is_none() || setting_grant(asked).is_some() || DUTY_KEYS.contains(&asked) {
        return format!(r#"<p class="notice">No setting here is named {}. Search for it above.</p>"#, esc(asked));
    }
    let row = SettingRow { key: asked.to_owned(), value: Value::Null, source: String::new(), doc: String::new() };
    format!(r#"<table class="cols"><tr><td><code>{}</code><p class="sub">Not in the list on this page.</p></td></tr>{}</table>"#, esc(asked), setting_form(&row, "/settings"))
}

fn draw_settings(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let view = if data.facts.contains_key("prefixes") && data.facts.contains_key("keys") {
        let f = |k: &str| data.facts.get(k).unwrap_or(&Value::Null);
        let product = if f("product").as_str() == Some("fab") { "fab" } else { "fleet" };
        let rows = f("rows").as_array().map_or(&[][..], Vec::as_slice);
        let shown: Vec<SettingRow> = rows.iter().map(|row| SettingRow {
            key: sv(row, "key").to_owned(), value: row.get("value").cloned().unwrap_or(Value::Null),
            source: sv(row, "source").to_owned(), doc: sv(row, "doc").to_owned(),
        }).collect();
        let prefixes = f("prefixes").as_array().map_or(&[][..], Vec::as_slice).iter().filter_map(|p| {
            let a = p.as_array()?;
            Some((a.first()?.as_str()?.to_owned(), a.get(1)?.as_u64()?))
        }).collect();
        SettingsView {
            product, keys_n: f("keys").as_u64().unwrap_or(0), changed_n: f("not_default").as_u64().unwrap_or(0),
            q: data.facts.get("q").and_then(Value::as_str).unwrap_or_else(|| qv(query, "q")), matched_n: f("matched").as_u64().unwrap_or(shown.len() as u64),
            show_pauses: product == "fleet" && shown.iter().any(|r| DUTY_KEYS.contains(&r.key.as_str())), shown, prefixes,
        }
    } else {
        let product = if qv(query, "product") == "fab" { "fab" } else { "fleet" };
        let mut entries = extract_settings(data.facts.get("document").unwrap_or(&Value::Null), product);
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        let keys_n = entries.len() as u64;
        let changed_n = entries.iter().filter(|e| e.source != "default").count() as u64;
        let show_pauses = product == "fleet" && entries.iter().any(|r| DUTY_KEYS.contains(&r.key.as_str()));
        let mut pref_map: BTreeMap<String, u64> = BTreeMap::new();
        for e in &entries { *pref_map.entry(e.key.split('.').next().unwrap_or(&e.key).to_owned()).or_insert(0) += 1; }
        let mut prefixes: Vec<(String, u64)> = pref_map.into_iter().collect();
        prefixes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let (q, needle) = (qv(query, "q"), qv(query, "q").to_ascii_lowercase());
        let mut matched: Vec<SettingRow> = entries.into_iter().filter(|e| if needle.is_empty() { e.source != "default" } else { e.key.to_ascii_lowercase().contains(&needle) }).collect();
        let matched_n = matched.len() as u64;
        matched.truncate(SETTINGS_ROWS_SHOWN);
        SettingsView { product, keys_n, changed_n, q, matched_n, shown: matched, prefixes, show_pauses }
    };
    let other = if view.product == "fleet" { "fab" } else { "fleet" };
    let eff_door = (view.product == "fleet").then_some(door).flatten();
    // The list stops at the first SETTINGS_ROWS_SHOWN of them, so its pager says the first, beside the whole count.
    let (page_rows, nav) = row_window_first(&view.shown, query, "page", "/settings", SETTINGS_PAGE_SIZE);
    let (asked, page) = (qv(query, "setting"), qv(query, "page"));
    // The key he came to change, if this page of the list does not hold it (an old link, a long match).
    let apart = view.shown.iter().find(|r| r.key == asked).filter(|_| !page_rows.iter().any(|r| r.key == asked));
    let rows_html: String = apart.into_iter().chain(page_rows).map(|row| {
        let open = !asked.is_empty() && row.key == asked;
        let act = if view.product == "fleet" && DUTY_KEYS.contains(&row.key.as_str()) { "Settings grant required".into() }
            else if open { String::new() }
            else { setting_change(eff_door, &row.key, view.q, page) };
        let val_cell = if row.value.as_str() == Some(signed::SIGN_IN) {
            signed::SIGN_IN.to_owned()
        } else if row.key == "judge.outward_allowed" {
            render_outward_allowed_cell(&row.value, &row.source)
                .unwrap_or_else(|| format!("<code>{}</code>", esc(&short_json(&row.value, 160))))
        } else {
            match &row.value {
                Value::Array(a) => format!(
                    r#"<details class="quiet"><summary>{} item{}</summary><code>{}</code></details>"#,
                    a.len(), if a.len() == 1 { "" } else { "s" }, esc(&short_json(&row.value, 160))
                ),
                Value::Object(m) => format!(
                    r#"<details class="quiet"><summary>{} field{}</summary><code>{}</code></details>"#,
                    m.len(), if m.len() == 1 { "" } else { "s" }, esc(&short_json(&row.value, 160))
                ),
                _ => format!("<code>{}</code>", esc(&short_json(&row.value, 160))),
            }
        };
        let form = if open && eff_door.is_some() && setting_grant(&row.key).is_none() && !DUTY_KEYS.contains(&row.key.as_str()) {
            setting_form(row, &format!("/settings?q={}&page={}", qenc(view.q), qenc(page)))
        } else { String::new() };
        // A description that lost a command to hiding says so once, whole; otherwise keep the full text.
        let doc_t = if row.doc.contains("`\u{2026}`") { signed::SIGN_IN.to_owned() } else { row.doc.clone() };
        format!(r#"<tr><td><code>{}</code><p class="sub">{}</p></td><td>{val_cell}</td><td>{}</td><td>{act}</td></tr>{form}"#, esc(&row.key), esc(&doc_t), esc(&row.source))
    }).collect();
    let lost = if asked.is_empty() || view.shown.iter().any(|r| r.key == asked) { String::new() }
        else { unlisted_setting(eff_door, asked) };
    let chips: String = view.prefixes.iter().map(|(k, n)| {
        if view.product == "fleet" {
            format!(r#"<a class="pill" href="?q={}.">{} {n}</a>"#, esc(&qenc(k)), esc(k))
        } else {
            format!(r#"<a class="pill" href="?product={}&amp;q={}.">{} {n}</a>"#, view.product, esc(&qenc(k)), esc(k))
        }
    }).collect();
    let age = ago_words(page_age_s(data, None).unwrap_or(0));
    // The switch says what it switches to: a bare product word beside a count reads as a second list.
    let product_label = if view.product == "fab" { "build runner" } else { view.product };
    let other_words = if other == "fab" { "build runner settings" } else { "fleet settings" };
    let setting_word = if view.keys_n == 1 { "setting" } else { "settings" };
    let head = format!(
        r#"<h1>Settings <small>{product_label}: {} {setting_word}, {} not at their default, read {age} ago</small> <a class="pill" href="?product={other}">{other_words}</a></h1><form class="find"><input type="hidden" name="product" value="{}"><input name="q" value="{}" placeholder="Find a setting" aria-label="Find a setting"></form>"#,
        view.keys_n, view.changed_n, view.product, esc(view.q)
    );
    let table = if rows_html.is_empty() { r#"<p class="sub">None.</p>"#.into() } else { format!(r#"{nav}<div class="scroll"><table class="cols keys"><tr><th>Setting</th><th>Value</th><th>Source</th><th></th></tr>{rows_html}</table></div>"#) };
    let more = if view.matched_n > view.shown.len() as u64 { format!(r#"<p class="sub">{} more: narrow the search.</p>"#, view.matched_n - view.shown.len() as u64) } else { String::new() };
    let list = if view.q.is_empty() {
        let open = if !asked.is_empty() || !page.is_empty() { " open" } else { "" };
        format!(r#"{lost}<details class="quiet"{open}><summary>Not at their default</summary>{table}{more}</details>"#)
    } else {
        format!(r#"<h2>{} match {}</h2>{lost}{table}{more}"#, view.matched_n, esc(view.q))
    };
    let how = if eff_door.is_some() { esc("A change is saved as yours, with your reason. A setting that steers who may do what is not changed from this list.") }
        else if view.product == "fleet" { crate::pages_b2::READS_ONLY.into() }
        else { esc("The build runner's settings are read here; your door does not change them yet.") };
    let pauses = if view.show_pauses {
        format!(
            r#"<p class="sub">Context-bounded compaction (power-compaction via <code>seatconfig.auto_compact_enabled</code>) holds a declared duty (Settings grant required). To pause it, use a seat with the settings grant and name the deadline, reason and duty holder or accepted loss.</p>{}"#,
            same_cli(&["fleet settings set seatconfig.auto_compact_enabled false --until 30m --because WHY --accept-loss WHY"])
        )
    } else { String::new() };
    let (gcmd, scmd) = (format!("{} settings get KEY", view.product), format!("{} settings set KEY VALUE --because WHY", view.product));
    let boot = if view.product == "fleet" { boot_return_section(data, eff_door) } else { String::new() };
    format!(r#"{head}{list}{boot}<details><summary>By area</summary><div class="chips">{chips}</div></details><p class="sub">{}</p>{}{pauses}"#, how, same_cli(&[&gcmd, &scmd]))
}

fn boot_action_rank(action: &str) -> u8 {
    match action {
        "failed" => 0,
        "unknown" => 1,
        "skip" => 4,
        "resumed" => 3,
        _ => 2,
    }
}

/// The seat boot-return section on the Settings page: the effective mode, return order and batch, and each seat's last boot-progress row (active outcomes prioritized ahead of skips, bounded for page weight).
fn boot_return_section(data: &PageData, door: Option<&str>) -> String {
    const ORDER_KEY: &str = "seats.node_return_order";
    const BATCH_KEY: &str = "seats.node_return_batch";
    const BOOT_PROGRESS_SHOWN: usize = 8;
    const BOOT_WHY_CHARS: usize = 96;
    let settings_err = data.facts.get("boot_settings_error").and_then(Value::as_str);
    let progress_err = data.facts.get("boot_progress_error").and_then(Value::as_str);
    let mode = data.facts.get("mode").cloned().unwrap_or(Value::Null);
    let order = data.facts.get("order").cloned().unwrap_or(Value::Null);
    let batch = data.facts.get("batch").cloned().unwrap_or(Value::Null);
    let mode_src = data.facts.get("mode_source").and_then(Value::as_str).unwrap_or("");
    let order_src = data.facts.get("order_source").and_then(Value::as_str).unwrap_or("");
    let batch_src = data.facts.get("batch_source").and_then(Value::as_str).unwrap_or("");
    let done_at = data.facts.get("done_at").cloned().unwrap_or(Value::Null);
    let rows = data.facts.get("progress").and_then(Value::as_array).cloned().unwrap_or_default();
    let has_any = settings_err.is_some()
        || progress_err.is_some()
        || !mode.is_null()
        || !order.is_null()
        || !batch.is_null()
        || !rows.is_empty();
    if !has_any { return String::new(); }
    let src_tag = |src: &str| if src == "default" { r#" <span class="sub">(default)</span>"# } else { "" };
    let mode_act = setting_change(door, BOOT_MODE_KEY, BOOT_MODE_KEY, "");
    let order_act = setting_change(door, ORDER_KEY, ORDER_KEY, "");
    let batch_act = setting_change(door, BATCH_KEY, BATCH_KEY, "");
    let edit_note = if door.is_some() {
        "Order and batch are yours to change here; each is set as you and kept in the ledger."
    } else {
        "Order and batch are read-only here."
    };
    let knobs = if let Some(err) = settings_err {
        format!(r#"<p class="sub">Could not read boot-return settings: {}</p>"#, esc(err))
    } else {
        let mode_cell = if mode.is_null() {
            "<em>not set</em>".to_owned()
        } else {
            format!("<code>{}</code>{}", esc(&val_text(&mode)), src_tag(mode_src))
        };
        let order_cell = match &order {
            Value::Array(a) if !a.is_empty() => format!("{}{}", a.iter().map(|t| esc(&val_text(t))).collect::<Vec<_>>().join(", "), src_tag(order_src)),
            Value::Array(_) => format!("<em>one tier, leads first</em>{}", src_tag(order_src)),
            _ => "<em>not set</em>".to_owned(),
        };
        let batch_cell = if batch.is_null() {
            "<em>not set</em>".to_owned()
        } else {
            format!("<code>{}</code>{}", esc(&val_text(&batch)), src_tag(batch_src))
        };
        format!(
            r#"<table class="cols"><tr><td><code>{BOOT_MODE_KEY}</code></td><td>{mode_cell} {mode_act}</td></tr><tr><td><code>{ORDER_KEY}</code></td><td>{order_cell} {order_act}</td></tr><tr><td><code>{BATCH_KEY}</code></td><td>{batch_cell} {batch_act}</td></tr></table>"#
        )
    };
    let progress = if let Some(err) = progress_err {
        format!(r#"<p class="sub">Could not read boot progress: {}</p>"#, esc(err))
    } else if rows.is_empty() {
        r#"<p class="sub">No boot-progress rows read yet.</p>"#.to_owned()
    } else {
        let mut failed_n = 0usize;
        let mut unknown_n = 0usize;
        let mut resumed_n = 0usize;
        let mut skip_n = 0usize;
        let mut other_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &rows {
            match sv(r, "action") {
                "failed" => failed_n += 1,
                "unknown" => unknown_n += 1,
                "resumed" => resumed_n += 1,
                "skip" => skip_n += 1,
                other if !other.is_empty() => *other_counts.entry(other).or_insert(0) += 1,
                _ => {}
            }
        }
        let mut summary_parts = Vec::new();
        if failed_n > 0 { summary_parts.push(format!("{failed_n} failed")); }
        if unknown_n > 0 { summary_parts.push(format!("{unknown_n} unknown")); }
        for (act, n) in &other_counts { summary_parts.push(format!("{n} {act}")); }
        if resumed_n > 0 { summary_parts.push(format!("{resumed_n} resumed")); }
        if skip_n > 0 { summary_parts.push(format!("{skip_n} skipped")); }
        let (mut acted, skipped): (Vec<&Value>, Vec<&Value>) = rows.iter().partition(|r| sv(r, "action") != "skip");
        acted.sort_by_key(|r| boot_action_rank(sv(r, "action")));
        let shown: Vec<&Value> = if rows.len() <= BOOT_PROGRESS_SHOWN {
            acted.iter().chain(skipped.iter()).copied().collect()
        } else {
            let mut pick: Vec<&Value> = acted.iter().copied().take(BOOT_PROGRESS_SHOWN).collect();
            let sample_skips = 4usize.saturating_sub(pick.len());
            pick.extend(skipped.iter().copied().take(sample_skips));
            pick
        };
        let rows_html: String = shown.iter().map(|r| {
            let seat = sv(r, "seat");
            let action = sv(r, "action");
            let why_raw = sv(r, "why");
            let why = if why_raw.chars().count() <= BOOT_WHY_CHARS {
                why_raw.to_owned()
            } else {
                format!("{}...", why_raw.chars().take(BOOT_WHY_CHARS).collect::<String>())
            };
            format!(r#"<tr><td><code>{}</code></td><td>{}</td><td class="sub">{}</td></tr>"#, esc(seat), esc(action), esc(&why))
        }).collect();
        // The boot return is read in the reader's own zone, by the same clock the other pages use, never an ISO string.
        let done = (!done_at.is_null()).then(|| stamp_epoch(&done_at)).flatten().filter(|at| at.is_finite() && *at > 0.0).map_or_else(String::new, |at| {
            let zone = Zone::local();
            let secs = at.floor() as i64;
            format!(" read {} {}", look_feed::stamp(at, now_f64(), &zone), esc(&zone.abbr_at(secs)))
        });
        let summary = if summary_parts.is_empty() { String::new() } else { format!(": {}", summary_parts.join(", ")) };
        let shown_acted = shown.iter().filter(|r| sv(r, "action") != "skip").count();
        let omitted = if rows.len() > shown.len() {
            let rest = rows.len() - shown.len();
            if shown_acted == acted.len() {
                format!(" ({rest} more skipped not shown; full list in ?format=json)")
            } else {
                format!(" ({rest} more not shown; full list in ?format=json)")
            }
        } else {
            String::new()
        };
        format!(
            r#"<details><summary>Last boot return{done}{summary}</summary><div class="scroll"><table class="cols"><tr><th>Seat</th><th>Action</th><th>Why</th></tr>{rows_html}</table></div><p class="sub">{omitted}</p></details>"#
        )
    };
    format!(
        r#"<h2>Boot return</h2>{knobs}{progress}<p class="sub">{edit_note}</p>"#
    )
}

// -- 3. signing -------------------------------------------------------------------------------

fn is_hex40(s: &str) -> bool { s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }
fn is_seat_name(s: &str) -> bool { !s.is_empty() && s.len() <= 81 && s.as_bytes()[0].is_ascii_alphanumeric() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) }
fn link_n(value: &str, href: &str) -> String { format!(r#"<a href="{}">{}</a>"#, esc(href), esc(value)) }
fn entry_links(seat: &str, seqs: &[Value]) -> String {
    let qs = qenc(seat);
    let mut o = seqs.iter().take(12).map(|s| { let t = val_text(s); link_n(&t, &format!("/signing?entry={qs}:{t}#record")) }).collect::<Vec<_>>().join(", ");
    if seqs.len() > 12 { o.push_str(&format!(" and {} more", seqs.len() - 12)); }
    o
}
fn signing_field<'a>(data: &'a PageData, snap: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    snap.and_then(|s| s.get(key)).or_else(|| data.facts.get(key)).or_else(|| data.facts.get("document").and_then(|d| d.get(key))).filter(|v| !v.is_null())
}

fn draw_signing_record(rec: &Value) -> String {
    let (kind, id, raw_st) = (sv(rec, "kind"), val_text(rec.get("id").unwrap_or(&Value::Null)), sv(rec, "state"));
    let st = if kind == "land" { match raw_st { "unaltered" => SELF_STRENGTH, "altered" => "ALTERED", "absent" => NO_RECORD, o => o } } else { raw_st };
    let why = sv(rec, "why");
    let mut said = format!("<p><b>{}</b>{}</p>", esc(if st == "ok" { "This record was read" } else { st }), if !why.is_empty() && st != NO_RECORD { format!(": {}", esc(why)) } else { String::new() });
    if !sv(rec, "line").is_empty() { said.push_str(&format!(r#"<p class="sub">{}</p>"#, esc(sv(rec, "line")))); }
    let body = if let Some(vals) = rec.get("values").filter(|v| !v.is_null()) { format!(r#"<pre class="txt">{}</pre>"#, esc(&serde_json::to_string_pretty(vals).unwrap_or_default())) }
        else if !sv(rec, "text").is_empty() { format!(r#"<pre class="txt">{}</pre>"#, esc(sv(rec, "text"))) }
        else if st == "ok" { r#"<p class="sub">What it says is shown when you are signed in.</p>"#.to_owned() } else { String::new() };
    if bopt(rec, "masked") && !body.is_empty() { said.push_str(r#"<p class="sub">[masked]; the record itself is unchanged</p>"#); }
    let cli = match sv(rec, "command") { "" => String::new(), c => same_cli(&[c]) };
    format!(r#"<div class="notice"><h2 id="record">Record <small>{} {}, read now</small></h2>{said}{body}{cli}<p class="sub"><a href="/signing">Back to every record</a></p></div>"#, esc(kind), esc(&id))
}

/// The page's clock: every instant is said in the reader's own zone.
struct Clock<'a> { now: f64, zone: &'a Zone }
impl Clock<'_> {
    fn say(&self, v: Option<&Value>) -> String { look_feed::stamp(v.and_then(stamp_epoch).unwrap_or(f64::NAN), self.now, self.zone) }
}

/// What the check of one seat's record came to.
enum SeatCheck { Clear, Altered(String), Unread(String) }
fn seat_check(row: &Value) -> SeatCheck {
    let st = row.get("status").unwrap_or(&Value::Null);
    let words = sv_any(st, &["check", "line"]);
    let rc = row.get("rc").or_else(|| st.get("rc")).and_then(Value::as_i64);
    let after = |mark: &str| words.strip_prefix(mark).map_or(words, |s| s.trim_start_matches([' ', ':'])).to_owned();
    if rc == Some(1) || words.contains("ALTERED") { return SeatCheck::Altered(after("ALTERED")); }
    if rc == Some(0) && !words.starts_with("UNKNOWN") { return SeatCheck::Clear; }
    SeatCheck::Unread(if words.is_empty() { "its check gave no answer".into() } else { after("UNKNOWN") })
}
/// Why a seat's requests were not read, in the notary's own words.
fn digest_why(row: &Value) -> &str {
    match (row.get("digest").map_or("", |d| sv(d, "line")), row.get("status").map_or("", |s| sv(s, "line"))) { ("", "") => "no reason was given", ("", l) | (l, _) => l }
}
fn land_at(row: &Value) -> Option<f64> { row.get("ts").and_then(stamp_epoch).or_else(|| row.get("at").and_then(stamp_epoch)).filter(|at| *at > 0.0) }
fn rows_of(doc: Option<&Value>) -> &[Value] { doc.and_then(|d| d.get("rows")).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
/// When another box last held a piece of this seat's record, or why that is not known.
fn witnessed(status: &Value, clock: &Clock<'_>) -> String {
    if status.get("witnessed_at").is_some_and(|v| !v.is_null()) { return clock.say(status.get("witnessed_at")); }
    match sv(status, "witness_unread") {
        why if !why.is_empty() => if why.starts_with(NO_WITNESS) { "no other box".into() } else { NOT_READ.into() },
        _ if status.get("witness_unread").is_some_and(Value::is_null)
            || status.get("check").and_then(Value::as_str).is_some_and(|c| !c.is_empty() && !c.starts_with("UNKNOWN")) => "none yet".into(),
        _ => NOT_READ.into(),
    }
}
/// A landed change as its author named it; its number when nothing here holds the name.
fn land_name(row: &Value) -> String {
    let subject = sv(row, "subject").trim();
    let subject = subject.strip_prefix("land ").unwrap_or(subject);
    if subject.is_empty() { format!("change {}", sv(row, "sha").chars().take(12).collect::<String>()) } else { clip(subject, 110) }
}

/// The end of a file's address: its folder and its name.
fn file_name(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    parts[parts.len().saturating_sub(2)..].join("/")
}

/// What one request asked for, in words, and the thing it names. The text arrives masked and cut (fleetd-front
/// notary/opinion.rs `page_digest`), so nothing here can bring a secret back.
fn asked_for(call: &Value) -> (&'static str, String) {
    let (tool, kind, text) = (sv(call, "tool"), sv(call, "kind"), sv(call, "text").trim());
    let named = |said: &'static str, what: &str| (said, clip(what, 70));
    if let Some(file) = text.strip_prefix("*** ").and_then(|t| t.split("File: ").nth(1)).and_then(|t| t.lines().next()) { return ("asked to change", file_name(file.trim())); }
    if text.is_empty() {
        // Its words are a signed-in reader's (crate::signed); what kind of request it was is anyone's.
        return (match kind { "read" => "asked to read a file", "edit" => "asked to change a file", "network" => "asked to reach the network", "command" => "asked to run a command", _ => "asked to use a tool" }, String::new());
    }
    if text.starts_with(['{', '[', '*']) { return if tool.is_empty() { ("asked to use a tool", String::new()) } else { named("asked to use", tool) }; }
    if text.starts_with("http://") || text.starts_with("https://") { return named("asked to fetch", text); }
    if tool.to_ascii_lowercase().ends_with("search") || matches!(tool, "Grep" | "Glob" | "grep") { return named("asked to search for", text); }
    if text.starts_with(['/', '~']) && !text.contains(char::is_whitespace) { return (match kind { "edit" => "asked to change", "read" => "asked to read", _ => "asked to run" }, file_name(text)); }
    let command = command_words(text);
    match command.split_once(" <<") {
        Some((program, _)) => ("asked to run a script in", program.trim_end_matches([' ', '-']).to_owned()),
        None => named("asked to run", &command),
    }
}

/// A command's program and first words, past the steps that only set the scene (`cd x &&`, `export A=b;`, `A=b cmd`).
fn command_words(text: &str) -> String {
    const SCENE: &[&str] = &["cd", "set", "export", "source", ".", "pushd", "umask", "unset"];
    let assigns = |w: &str| w.split_once('=').is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    let mut rest = text.trim_start();
    loop {
        let end = ["&&", ";", "\n"].iter().filter_map(|s| rest.find(s).map(|at| (at, s.len()))).min();
        let step = end.map_or(rest, |(at, _)| &rest[..at]).trim();
        let mut words = step.split_whitespace();
        let first = words.next().unwrap_or("");
        let scene = first.is_empty() || first.starts_with('#') || SCENE.contains(&first) || (assigns(first) && words.next().is_none());
        match end { Some((at, len)) if scene && !rest[at + len..].trim().is_empty() => rest = rest[at + len..].trim_start(), _ => break }
    }
    while let Some((_, after)) = rest.split_once(' ').filter(|(w, _)| assigns(w) && !w.contains(['"', '\''])) { rest = after.trim_start(); }
    let first_line = rest.lines().next().unwrap_or("");
    let stop = [" && ", "; ", " | ", " 2>", " > "].iter().filter_map(|s| first_line.find(s)).min().filter(|_| !first_line.contains(" <<")).unwrap_or(first_line.len());
    let line = first_line[..stop].split_whitespace().collect::<Vec<_>>().join(" ");
    match line.split_once(' ') { Some((program, args)) if program.starts_with('/') => format!("{} {args}", program.rsplit('/').next().unwrap_or(program)), _ => line }
}

fn agents_word(n: u64) -> &'static str { if n == 1 { "agent" } else { "agents" } }

fn draw_signing_agents(seats: Option<&Value>, clock: &Clock<'_>) -> String {
    let title = r#"<h2 id="agents">What your agents did <small>last 24 hours, from each seat&#39;s record of its tool calls</small></h2>"#;
    let Some(seats) = seats else { return format!(r#"{title}<p class="notice warn">UNKNOWN: seat notary logs are not bound to this console.</p>"#); };
    match sv(seats, "state") {
        "no reader" => return format!(r#"{title}<p>Not recorded yet. Each seat&#39;s record of its tool calls is read by <code>fleet notary digest SEAT</code>, which is not in this release yet; this section fills in when it is.</p>"#),
        "reading" => return format!(r#"{title}<p class="sub">Not read yet: {}.</p>"#, esc(match sv(seats, "why") { "" => "reading", w => w })),
        "ok" => {}
        other => return format!(r#"{title}<p class="notice warn">{}: {}</p>"#, esc(other), esc(sv(seats, "why"))),
    }
    let rows = rows_of(Some(seats));
    if rows.is_empty() {
        return format!(r#"{title}<p>Not recorded yet. No seat keeps a record of its tool calls yet (seats with a model proxy: {}). A seat starts one when named in <code>notary.seats</code> (proxy <code>notary.enabled</code> or hook-recorded <code>notary/notary.jsonl</code>).</p>"#, count_words(seats, "proxied"));
    }
    // An agent that wrote nothing down and whose record checked clear has nothing to show; one nobody could check does.
    let (idle, mut busy): (Vec<&Value>, Vec<&Value>) = rows.iter().partition(|r| r.get("digest").and_then(|d| u64_val(d, &["calls"])) == Some(0) && matches!(seat_check(r), SeatCheck::Clear));
    busy.sort_by_key(|r| std::cmp::Reverse(r.get("digest").and_then(|d| u64_val(d, &["calls"]))));
    let lines: Vec<(String, Vec<String>, String)> = busy.iter().map(|row| {
        let (seat, d) = (sv(row, "seat"), row.get("digest").unwrap_or(&Value::Null));
        let mark = match seat_check(row) { SeatCheck::Altered(_) => " <b>ALTERED</b>", SeatCheck::Unread(_) => " <small>not checked</small>", SeatCheck::Clear => "" };
        let witnessed = witnessed(row.get("status").unwrap_or(&Value::Null), clock);
        (format!("seat-{seat}"), vec![format!("<b>{}</b>{mark}", esc(seat)), count_words(d, "calls"), len_words(d, "failed"), len_words(d, "touching_secrets"), witnessed], draw_signing_agent(row))
    }).collect();
    let table = if lines.is_empty() { String::new() } else { look_feed::opening_rows(&["Agent", "Asked", "Failed", "Key files", "Last witnessed"], &lines) };
    let idle_h = if idle.is_empty() { String::new() } else {
        // When another box last took a copy is the date of the last thing it did write.
        let names: Vec<String> = idle.iter().map(|row| {
            let copy = row.get("status").filter(|s| s.get("witnessed_at").is_some_and(|v| !v.is_null())).map_or_else(String::new, |s| format!(" (last copied to another box {})", witnessed(s, clock)));
            format!(r#"<span id="seat-{}">{}</span>{copy}"#, esc(sv(row, "seat")), esc(sv(row, "seat")))
        }).collect();
        look_feed::folded(&format!("Nothing written down in the last 24 hours: {}.", names.join(", ")))
    };
    // Two counts, never a share: a seat without a model proxy can keep the record too, through its hooks.
    let kept = format!(r#"<p class="sub">{} {} keep{} this record. Seats with a model proxy: {}. Read {}.</p>"#, rows.len(), agents_word(rows.len() as u64), if rows.len() == 1 { "s" } else { "" }, count_words(seats, "proxied"), clock.say(seats.get("read_at")));
    format!("{title}{table}{idle_h}{kept}")
}

/// What one agent's row opens to: the sentence, the entries it rests on, what the sorter picked out, and the jobs.
fn draw_signing_agent(row: &Value) -> String {
    let (seat, qs, d) = (sv(row, "seat"), qenc(sv(row, "seat")), row.get("digest").unwrap_or(&Value::Null));
    let check = match seat_check(row) { SeatCheck::Clear => String::new(), SeatCheck::Altered(why) => format!("<p><b>ALTERED</b>: {}</p>", esc(&why)), SeatCheck::Unread(why) => format!("<p>Its record was not checked: {}</p>", esc(&why)) };
    if u64_val(d, &["calls"]).is_none() { return format!("{check}<p>Its requests were not read: {}</p>", esc(digest_why(row))); }
    let entry = |seq: &str| link_n(seq, &format!("/signing?entry={qs}:{seq}#record"));
    let span = match (d.get("first").filter(|v| !v.is_null()), d.get("last").filter(|v| !v.is_null())) {
        (Some(f), Some(l)) => format!("entries {} to {}", entry(&val_text(f)), entry(&val_text(l))),
        _ => "no entries in this period".into(),
    };
    let mut kp = Vec::new();
    let mut other = 0u64;
    if let Some(km) = d.get("kinds").and_then(Value::as_object) {
        for (k, s1, s2) in [("read", "read", "reads"), ("edit", "edit", "edits"), ("command", "command", "commands"), ("network", "network call", "network calls")] {
            if let Some(n) = km.get(k).and_then(Value::as_u64).filter(|&n| n > 0) { kp.push(format!("{} {}", count_commas(n), if n == 1 { s1 } else { s2 })); }
        }
        other = km.iter().filter(|(k, _)| !matches!(k.as_str(), "read" | "edit" | "command" | "network")).filter_map(|(_, v)| v.as_u64()).sum();
    }
    if other > 0 { kp.push(format!("{} other", count_commas(other))); }
    let kinds = if !d.get("kinds").is_some_and(Value::is_object) { NOT_READ.into() } else if kp.is_empty() { "none".into() } else { kp.join(", ") };
    let (failed, secrets, worth, jobs) = (arr_field(d, "failed"), arr_field(d, "touching_secrets"), arr_field(d, "worth"), arr_field(d, "jobs"));
    let worth_h = if d.get("worth").and_then(Value::as_array).is_none() { format!("<p>Worth a look: {NOT_READ}.</p>") } else if worth.is_empty() { "<p>Worth a look: none by the sorter&#39;s rules.</p>".into() } else {
        let items: String = worth.iter().map(|c| {
            let mut fl: Vec<String> = c.get("flags").and_then(Value::as_array).map(|a| a.iter().map(val_text).collect()).unwrap_or_default();
            if sv(c, "kind") == "network" { fl.push("network".into()); }
            if bopt(c, "failed") { fl.push("refused or failed".into()); }
            format!(r#"<li>entry {} <code>{}</code> {} <span class="sub">({})</span></li>"#, entry(&val_text(c.get("seq").unwrap_or(&Value::Null))), esc(sv(c, "tool")), esc(&clip(sv(c, "text"), 140)), esc(&fl.join(", ")))
        }).collect();
        format!("<p>Worth a look:</p><ul>{items}</ul>")
    };
    let jobs_h = if jobs.is_empty() { String::new() } else {
        // The digest names them oldest first; the newest are the highest entry numbers.
        let mut sh: Vec<&Value> = jobs.iter().collect();
        sh.sort_by_key(|p| std::cmp::Reverse(p.get(0).and_then(Value::as_i64)));
        sh.truncate(JOBS_SHOWN);
        let named: String = sh.iter().map(|p| {
            let (seq, job) = p.as_array().map(|a| (a.first().map_or_else(String::new, val_text), a.get(1).map_or_else(String::new, val_text))).unwrap_or_default();
            format!("<li>entry {} ran as job <code>{}</code></li>", entry(&seq), esc(&job))
        }).collect();
        let more = jobs.len().saturating_sub(sh.len());
        let mp = if more > 0 { format!(r#"<p class="sub">and {} more, each named in the record by its entry number.</p>"#, count_commas(more as u64)) } else { String::new() };
        format!("<p>{} of these calls ran as a job on this machine, which keeps its own record of what the job then did; the newest {}:</p><ul>{named}</ul>{mp}", count_commas(jobs.len() as u64), sh.len())
    };
    format!(
        r#"{check}<p>In the last 24 hours this seat&#39;s agents asked to run <b>{}</b> things, and <b>{}</b> results came back. <span class="sub">{span}</span></p><ul><li>What they asked for: {}</li><li>Nothing was blocked: every call is recorded, and none is blocked.</li><li>Results that say the call was refused or failed: <b>{}</b>{}</li><li>Calls that touched a key or environment file: <b>{}</b>{}</li></ul>{worth_h}{jobs_h}<p class="sub">The kinds, the flags and &quot;worth a look&quot; are a sorter&#39;s opinion (plain rules, then the local embedder); the entry numbers and what they hold are the record.</p>"#,
        count_words(d, "calls"), count_words(d, "results"), esc(&kinds),
        len_words(d, "failed"), if failed.is_empty() { String::new() } else { format!(": entries {}", entry_links(seat, failed)) },
        len_words(d, "touching_secrets"), if secrets.is_empty() { String::new() } else { format!(": entries {}", entry_links(seat, secrets)) }
    )
}

fn draw_signing_kinds(lands: Option<&Value>, seats: Option<&Value>, transport: Option<&Value>, chat: Option<&Value>, chain: Option<&Value>, chain_count: Option<u64>, clock: &Clock<'_>) -> String {
    let mut rows: Vec<(String, String, String, String, String, String, String)> = Vec::new();
    if let Some(l) = lands.filter(|l| matches!(sv(l, "state"), "ok" | "unchecked")) {
        // Only rows with a receipt count as kept records; absent and unreadable (other-host) rows are not kept receipts.
        let all_lr = rows_of(Some(l));
        let lr: Vec<&Value> = all_lr.iter().filter(|r| matches!(sv(r, "state"), "unaltered" | "altered" | "unchecked")).collect();
        let unread_n = all_lr.iter().filter(|r| sv(r, "state") == "unreadable").count();
        let (alt, chk) = (lr.iter().filter(|r| sv(r, "state") == "altered").count(), lr.iter().filter(|r| sv(r, "state") == "unaltered").count());
        let mut receipts_gone = None;
        let (cnt, st, sub, since, changed) = if let Some(until) = l.get("receipts_until").and_then(Value::as_f64) {
            let mut why = no_receipt_since(until, clock.now, clock.zone);
            if unread_n > 0 { let _ = write!(why, " ({unread_n} on checkouts not on this host)"); }
            // `sub` is plain words; the date in this one is markup, so it goes in as it is.
            receipts_gone = Some(why);
            (link_n(NO_RECORD, "/landed"), NO_RECORD.into(), String::new(), NO_RECORD.into(), "not checked".into())
        } else if lr.is_empty() {
            let why = if unread_n > 0 { format!("{unread_n} on checkouts not on this host; no receipt read here") } else { "the push hook keeps no receipt here now".into() };
            (link_n("0", "/landed"), NO_RECORD.into(), why, NO_RECORD.into(), "not checked".into())
        } else {
            let (st, sub) = if sv(l, "state") == "unchecked" {
                (format!("{NOT_YET} as a checked receipt"), "the push hook keeps these; the check is not in this release yet".into())
            } else {
                (if chk > 0 { SELF_STRENGTH } else if alt > 0 { "ALTERED" } else { "not checked" }.into(), format!("{chk} receipts read as the hook wrote them"))
            };
            let since = l.get("oldest").filter(|v| !v.is_null()).map_or_else(|| NO_RECORD.into(), |v| format!("{} (older ones are pruned)", clock.say(Some(v))));
            let ch = if sv(l, "state") == "ok" { alt.to_string() } else { "not checked".into() };
            (link_n(&format!("{}{}", lr.len(), if bopt(l, "capped") { " or more" } else { "" }), "/landed"), st, sub, since, ch)
        };
        rows.push(("Changes that landed".into(), cnt, esc(&st), receipts_gone.unwrap_or_else(|| esc(&sub)), since, "none: no other box holds them".into(), changed));
    } else {
        rows.push(("Changes that landed".into(), NO_RECORD.into(), esc(lands.map_or("not bound", |l| sv(l, "state"))), esc(lands.map_or("land receipts are not bound here", |l| sv(l, "why"))), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
    }
    if let Some(s) = seats.filter(|s| sv(s, "state") == "ok") {
        let srows = rows_of(Some(s));
        if !srows.is_empty() {
            for r in srows {
                let (seat, st) = (sv(r, "seat"), r.get("status").unwrap_or(&Value::Null));
                let chk = seat_check(r);
                let words = match sv_any(st, &["check", "line"]) {
                    "" => match &chk { SeatCheck::Clear => "unchanged", SeatCheck::Altered(_) => "ALTERED", SeatCheck::Unread(_) => "no check run" },
                    w => w,
                };
                let head = st.get("witnessed_seq").filter(|v| !v.is_null()).map_or_else(|| witnessed(st, clock), |w| { let ws = val_text(w); format!("entry {} at {}", link_n(&ws, &format!("/signing?entry={}:{ws}#record", qenc(seat))), clock.say(st.get("witnessed_at"))) });
                let cnt = st.get("entries").filter(|v| !v.is_null()).map_or_else(|| NOT_READ.into(), |e| link_n(&val_text(e), &format!("/signing?tab=agents#seat-{seat}")));
                let ch = match chk { SeatCheck::Altered(_) => "1", SeatCheck::Clear => "0", SeatCheck::Unread(_) => "not checked" };
                rows.push((format!("{}&#39;s record of its tool calls", esc(seat)), cnt, esc(words), format!("box {}", esc(sv(r, "box"))), r.get("begins").filter(|v| !v.is_null()).map_or_else(|| NOT_READ.into(), |v| clock.say(Some(v))), head, ch.into()));
            }
        } else {
            rows.push(("Seats&#39; records of their tool calls".into(), NOT_YET.into(), NOT_YET.into(), "no seat keeps a record of its tool calls yet".into(), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
        }
    } else {
        let st = seats.map_or("not bound", |s| match sv(s, "state") { "" => "UNKNOWN", w => w });
        let sub = seats.map_or("seat notary logs are not bound to this console", |s| match sv(s, "why") { "" => "no reason was given", w => w });
        rows.push(("Seats&#39; records of their tool calls".into(), NOT_READ.into(), esc(st), esc(sub), NOT_READ.into(), NOT_READ.into(), "not checked".into()));
    }
    rows.push(("Paid test runs".into(), NOT_YET.into(), NOT_YET.into(), format!(r#"fleet keeps no receipt for a paid test run yet; when kept here it reads &quot;{}&quot;"#, esc(SIGNED_STRENGTH)), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
    let chat_rows = chat.and_then(|c| if sv(c, "state") == "reading" { Some("reading".into()) } else { u64_val(c, &["rows"]).map(|n| n.to_string()) }).unwrap_or_else(|| NOT_READ.into());
    if let Some(tr) = transport.filter(|t| t.get("refused").is_none()) {
        let last = tr.get("lines").and_then(Value::as_array).and_then(|a| a.last()).map(val_text).unwrap_or_default();
        rows.push(("Chat messages".into(), link_n(&chat_rows, "/chat"), "not checked as a whole history".into(), if last.is_empty() { String::new() } else { esc(&last) }, NO_RECORD.into(), "none: no other box holds them".into(), r#"not checked <span class="cli">see <code>fleet chat verify</code></span>"#.into()));
    } else {
        rows.push(("Chat messages".into(), link_n(&chat_rows, "/chat"), "not read".into(), esc(transport.map_or("chat.transport is not bound here", |t| sv(t, "refused"))), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
    }
    let ver = chain.and_then(|c| c.get("verified").and_then(Value::as_bool));
    let prefix = chain.is_some_and(|c| bopt(c, "prefix_verified"));
    let cw = match ver { Some(false) => "ALTERED", Some(true) => "no signature: the links are unbroken, and anyone who can write this file could rebuild them", None if prefix => "links unbroken through the last complete record", None => "not checked" };
    if !rules_dead(chain, clock.now) {
        rows.push(("Rule records".into(), link_n(&chain_count.map_or_else(|| NOT_READ.into(), |n| n.to_string()), "/signing?tab=rules"), esc(cw), "a hash chain with no key in it".into(), chain.and_then(|c| c.get("oldest")).filter(|v| !v.is_null()).map_or_else(|| NO_RECORD.into(), |v| clock.say(Some(v))), "none: no other box holds it".into(), match ver { Some(false) => "1".into(), None if !prefix => "not checked".into(), _ => "0".into() }));
    }
    let body: String = rows.into_iter().map(|(n, c, st, sub, since, hd, ch)| format!(r#"<tr><td class="prose"><b>{n}</b></td><td class="id" data-l="How many">{c}</td><td class="prose"><b>{st}</b><p class="sub">{sub}</p></td><td data-l="Kept since">{since}</td><td data-l="Last held by another box">{hd}</td><td data-l="Changed since">{ch}</td></tr>"#)).collect();
    format!(r#"<h2 id="records">What can be checked <small>each kind of record fleet keeps, and how far its check goes</small></h2><div class="scroll"><table class="cols"><tr><th class="prose">Record</th><th class="id">How many</th><th class="prose">What its check shows</th><th>Kept since</th><th>Last held by another box</th><th>Changed since</th></tr>{body}</table></div>"#)
}

/// The one line that stands where a column of receipts would say nothing.
pub(crate) fn no_receipt_since(at: f64, now: f64, zone: &Zone) -> String { format!("No receipt is kept for a change landed since {}.", look_feed::stamp(at, now, zone)) }

/// What the Signing page draws from, each source as it was read.
struct Signing<'a> {
    lands: Option<&'a Value>,
    seats: Option<&'a Value>,
    transport: Option<&'a Value>,
    identity: Option<&'a Value>,
    chain: Option<&'a Value>,
    events: Option<&'a Value>,
    chat: Option<&'a Value>,
    chain_recs: &'a [Value],
    clock: Clock<'a>,
    /// A reader without a session, whose page lost its words (crate::signed).
    withheld: bool,
    /// How long a held reading of the agents' records stands for now (console.signing_seats_ttl_s and the page's own hold).
    hold_s: f64,
}

/// How long the names of the parts nobody could check may be beside their count: one line of a phone.
const UNCHECKED_CHARS: usize = 14;

impl Signing<'_> {
    /// Every record that no longer reads as it was written, one line each.
    fn altered(&self, record: Option<&Value>) -> Vec<String> {
        let mut out = Vec::new();
        let rows = rows_of(self.lands);
        let land = |sha: &str| link_n(&sha.chars().take(12).collect::<String>(), &format!("/signing?land={sha}#record"));
        if let Some(rec) = record.filter(|r| sv(r, "kind") == "land" && sv(r, "state") == "altered") {
            let rid = sv(rec, "id");
            if !rows.iter().any(|r| sv(r, "sha") == rid && sv(r, "state") == "altered") {
                out.push(format!("Land receipt for {} is <b>ALTERED</b>: its fresh read no longer matches what the push hook wrote ({}).", land(rid), esc(sv(rec, "why"))));
            }
        }
        for row in rows.iter().filter(|r| sv(r, "state") == "altered") {
            out.push(format!("Land receipt for {} is <b>ALTERED</b>: it no longer matches what the push hook wrote ({}).", land(sv(row, "sha")), esc(sv(row, "why"))));
        }
        for row in rows_of(self.seats) {
            if let SeatCheck::Altered(said) = seat_check(row) {
                out.push(format!("{}&#39;s record of its tool calls is <b>ALTERED</b>: {}", esc(sv(row, "seat")), esc(&said)));
            }
        }
        if let Some(ch) = self.chain.filter(|c| sv(c, "state") == "ok" && c.get("verified").and_then(Value::as_bool) == Some(false)) {
            out.push(format!("The premise chain is <b>ALTERED</b>: {}", esc(sv(ch, "detail"))));
        }
        out
    }

    /// Everything that could not be read or checked, by name, with the reason.
    fn unread(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let none = if self.withheld { signed::SIGN_IN_WHY } else { "no reason was given" };
        let mut say = |what: &str, why: &str| out.push((what.to_owned(), clip(if why.is_empty() { none } else { look_feed::unchecked(why) }, 120)));
        match self.seats {
            None => say("the agents' records", "not bound to this console"),
            Some(s) if sv(s, "state") != "ok" => say("the agents' records", sv(s, "why")),
            Some(s) => for row in rows_of(Some(s)) {
                if let SeatCheck::Unread(why) = seat_check(row) { say(sv(row, "seat"), &why); }
                if row.get("digest").and_then(|d| u64_val(d, &["calls"])).is_none() { say(&format!("{}'s requests", sv(row, "seat")), digest_why(row)); }
            },
        }
        // The check against another box's copy is half of what a seat's check says; without it only this box spoke.
        let copies: Vec<&str> = rows_of(self.seats).iter().filter_map(|r| r.get("status").map(|s| sv(s, "witness_unread"))).filter(|why| !why.is_empty() && !why.starts_with(NO_WITNESS)).collect();
        if let Some(why) = copies.first() { say(&format!("the other box's copy of {} {} records", copies.len(), if copies.len() == 1 { "agent's" } else { "agents'" }), why); }
        match self.lands {
            None => say("the landed changes", "not bound to this console"),
            Some(l) if !matches!(sv(l, "state"), "ok" | "unchecked") => say("the landed changes", sv(l, "why")),
            Some(l) => {
                let rows = rows_of(Some(l));
                let missed: Vec<&Value> = rows.iter().filter(|r| !matches!(sv(r, "state"), "unaltered" | "altered" | "absent")).collect();
                if let Some(first) = missed.first() { say(&format!("{} of {} landed changes", missed.len(), rows.len()), sv(first, "why")); }
            }
        }
        match self.chain {
            Some(c) if sv(c, "state") != "ok" => say("the rule records", sv_any(c, &["why", "path"])),
            Some(c) if !c.get("verified").is_some_and(Value::is_boolean) => say("the rule records", match sv(c, "detail") { "" => "their links were not checked", d => d }),
            None => say("the rule records", "not bound to this console"),
            _ => {}
        }
        for (what, doc) in [("the seat keys", self.identity), ("the chat transport", self.transport)] {
            match doc { None => say(what, "not bound to this console"), Some(d) => if let Some(why) = d.get("refused").and_then(Value::as_str) { say(what, why); } }
        }
        out
    }

    /// When the agents' records were read, once that is longer ago than a held reading stands for: the newer one runs
    /// behind the page (crate::backing `read_signing_seats`) and may be slow, or never come back.
    fn old_reading(&self) -> Option<String> {
        let at = self.seats?.get("read_at").and_then(stamp_epoch)?;
        (self.clock.now - at > self.hold_s).then(|| look_feed::stamp(at, self.clock.now, self.clock.zone))
    }

    /// How many agents wrote down how many requests; what nobody could read is in [`Signing::unread`], with its reason.
    fn requests(&self) -> String {
        let rows = rows_of(self.seats.filter(|s| sv(s, "state") == "ok"));
        let calls: Vec<u64> = rows.iter().filter_map(|r| r.get("digest").and_then(|d| u64_val(d, &["calls"]))).collect();
        let whole = self.seats.is_some_and(|s| sv(s, "state") == "ok") && calls.len() == rows.len();
        if calls.is_empty() && !whole { return format!("What your agents asked for was <b>{NOT_READ}</b>."); }
        let (sum, agents) = (calls.iter().fold(0u64, |a, n| a.saturating_add(*n)), calls.iter().filter(|n| **n > 0).count() as u64);
        let span = self.old_reading().map_or_else(|| "in the last 24 hours".into(), |at| format!("in the 24 hours before {at}"));
        format!("<b>{agents}</b> {} wrote down {}<b>{}</b> request{} {span}.", agents_word(agents), if whole { "" } else { "at least " }, count_commas(sum), if sum == 1 { "" } else { "s" })
    }

    /// How many changes landed in the day, and how many of them keep a receipt that reads as it was written.
    fn landed(&self) -> String {
        let Some(lands) = self.lands.filter(|l| matches!(sv(l, "state"), "ok" | "unchecked")) else {
            return format!("What landed was <b>{NOT_READ}</b>.");
        };
        let rows = rows_of(Some(lands));
        let day: Vec<&Value> = rows.iter().filter(|r| land_at(r).is_some_and(|at| at >= self.clock.now - 86_400.0)).collect();
        // A land the ledger does not date may be today's: it is said, never left out.
        let undated = match rows.iter().filter(|r| land_at(r).is_none()).count() {
            0 => String::new(),
            n => format!(" <b>{n}</b> change{} landed at a time that was not read.", if n == 1 { "" } else { "s" }),
        };
        if day.is_empty() && lands.get("day").and_then(Value::as_u64).unwrap_or(0) == 0 { return if undated.is_empty() { "No change landed.".into() } else { undated.trim_start().to_owned() }; }
        // Home's count of the day, where it was read; else the list, which cut short of leaving the day is a floor.
        let count = lands.get("day").and_then(Value::as_u64).map_or(day.len(), |n| n as usize);
        let floor = if lands.get("day").is_some() { bopt(lands, "partial") } else { bopt(lands, "capped") && day.len() == rows.len() };
        let one = count == 1 && !floor;
        let sealed = day.iter().filter(|r| sv(r, "state") == "unaltered").count();
        let kept = match lands.get("receipts_until") {
            Some(at) => at.as_f64().map_or_else(String::new, |at| format!(" {}", no_receipt_since(at, self.clock.now, self.clock.zone))),
            None if sealed == count => format!(", {} a sealed receipt", if one { "with" } else { "each with" }),
            None if day.len() < count => format!(", {sealed} of the newest {} with a sealed receipt that could be read", day.len()),
            None => format!(", {sealed} of them with a sealed receipt that could be read"),
        };
        let stop = if lands.get("receipts_until").is_some() { "" } else { "." };
        let lead = if lands.get("receipts_until").is_some() { "." } else { "" };
        format!("<b>{count}{}</b> change{} landed{lead}{kept}{stop}{undated}", if floor { " or more" } else { "" }, if one { "" } else { "s" })
    }

    /// The newest things that were written down: what agents asked for, and what landed. Never the unsigned machine log.
    fn feed(&self) -> String {
        let mut sources = Vec::new();
        let mut silent = Vec::new();
        for row in rows_of(self.seats) {
            let (seat, d) = (sv(row, "seat"), row.get("digest").unwrap_or(&Value::Null));
            let Some(newest) = d.get("newest").and_then(Value::as_array) else {
                if u64_val(d, &["calls"]) != Some(0) { silent.push(esc(seat)); }
                continue;
            };
            sources.push(newest.iter().map(|c| {
                let (said, what) = asked_for(c);
                let seq = val_text(c.get("seq").unwrap_or(&Value::Null));
                look_feed::Event {
                    at: c.get("t").and_then(stamp_epoch).unwrap_or(0.0), who: seat.to_owned(),
                    said: said.into(), what, note: if bopt(c, "failed") { "refused or failed".into() } else { String::new() },
                    detail: [sv(c, "tool"), sv(c, "text")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(": "),
                    href: format!("/signing?entry={}:{seq}#record", qenc(seat)),
                }
            }).collect::<Vec<_>>());
        }
        sources.push(rows_of(self.lands).iter().filter_map(|r| {
            let note = match sv(r, "state") {
                "unaltered" => match (sv(r, "verdict"), u64_val(r, &["reds"])) {
                    ("PASS", Some(0)) => "its tests passed".into(),
                    ("PASS", Some(n)) => format!("its test run passed with {n} red"),
                    ("", _) => "its test verdict was not read".into(),
                    (v, _) => format!("its test run says {v}"),
                },
                "altered" => "its receipt is ALTERED".into(),
                // Said once, over the list, where no change of late has one.
                "absent" if self.lands.is_some_and(|l| l.get("receipts_until").is_some()) => String::new(),
                "absent" => "no receipt was kept".into(),
                _ => "its receipt was not read".into(),
            };
            land_at(r).map(|at| look_feed::Event { at, who: String::new(), said: format!("Landed: {}", land_name(r)), what: String::new(), note, detail: String::new(), href: format!("/signing?land={}#record", sv(r, "sha")) })
        }).collect());
        let silent = if silent.is_empty() { String::new() } else { look_feed::folded(&silent.iter().map(|s| format!("{s}&#39;s newest requests were not read.")).collect::<Vec<_>>().join(" ")) };
        let list = if sources.iter().all(Vec::is_empty) { "<p>Nothing to show here yet.</p>".into() } else { look_feed::feed(sources, FEED_SHOWN, self.clock.now, self.clock.zone, !self.withheld) };
        format!("<h2>The newest things written down <small>from each agent, and what landed</small></h2>{list}{silent}")
    }

    fn now(&self, altered: bool, read_at: Option<&Value>) -> String {
        let unread = self.unread();
        let checked = rows_of(self.seats).len() + rows_of(self.lands).len() + self.chain_recs.len();
        let first = if !unread.is_empty() {
            // The parts are named on the line where that keeps it one line on a phone; the press lists each with its reason.
            let named = unread.iter().map(|(what, _)| what.as_str()).collect::<Vec<_>>().join(", ");
            let named = if named.chars().count() <= UNCHECKED_CHARS { named } else { "see which".into() };
            let parts: Vec<String> = unread.iter().map(|(what, why)| format!("<b>{}</b> ({})", esc(what), esc(why))).collect();
            look_feed::verdict_fold(&format!("{} part{} could not be checked: {named}", unread.len(), if unread.len() == 1 { "" } else { "s" }), &parts)
        } else if altered { String::new() } else if checked == 0 {
            look_feed::verdict(look_feed::Mood::Unsure, "There is nothing here to check yet.")
        } else if let Some(at) = self.old_reading() {
            look_feed::verdict(look_feed::Mood::Unsure, &format!("Nothing kept here read as changed when it was last read. No newer reading of the agents&#39; records has come back since {at}."))
        } else {
            look_feed::verdict(look_feed::Mood::Good, "Nothing kept here reads as changed.")
        };
        let seats_at = self.seats.and_then(|s| s.get("read_at")).filter(|v| !v.is_null()).map_or_else(|| "at a time that was not recorded".into(), |v| format!("at {}", self.clock.say(Some(v))));
        let page_at = read_at.map_or_else(String::new, |v| format!("; everything else at {}", self.clock.say(Some(v))));
        format!(
            r#"{}{first}{}<p class="sub">Agents&#39; records read {seats_at}{page_at}. Like a notary: it shows that a record still reads as it was written, <a href="/signing?tab=proves">as far as its check goes</a>. It does not say the work was right.</p>"#,
            look_feed::headline(&format!("{} {}", self.requests(), self.landed())), self.feed()
        )
    }

    fn proves(&self) -> String {
        let count = self.chain.map_or(Some(self.chain_recs.len() as u64), |c| u64_val(c, &["count"]).or_else(|| c.get("records").and_then(Value::as_array).map(|r| r.len() as u64)));
        let limits: String = LIMITS.iter().map(|s| format!("<p>{}</p>", esc(s))).collect();
        format!(
            r#"<p>{}</p>{}<h2 id="limits">What this does not show</h2>{limits}{}"#, esc(SIGNING_LIMIT),
            draw_signing_kinds(self.lands, self.seats, self.transport, self.chat, self.chain, count, &self.clock),
            same_cli(&["fleet notary SHA --json", "fleet notary status SEAT", "fleet notary digest SEAT", "fleet chat transport status", "fleet chat verify", "fleet premise-check ID", "fab records list"])
        )
    }

    fn keys(&self) -> String {
        let chat = r#"<h2 id="transport">Chat messages <small>the chat transport&#39;s own count</small></h2>"#;
        let chat = if let Some(tr) = self.transport.filter(|t| t.get("refused").is_none()) {
            let lines: String = ["lines", "notes"].iter().flat_map(|&k| arr_field(tr, k)).map(|i| format!("<p>{}</p>", esc(&val_text(i)))).collect();
            let lines = if !lines.is_empty() { lines } else { format!("<p class=\"sub\">{}.</p>", if self.withheld { signed::SIGN_IN } else { "The chat service answered with no count" }) };
            format!("{chat}{lines}")
        } else {
            format!(r#"{chat}<p class="notice warn">UNKNOWN: {}</p>"#, esc(self.transport.map_or("chat.transport is not bound to this console", |t| sv(t, "refused"))))
        };
        let keys = r#"<h2 id="identity">Seat keys <small>which key a caller could read, not which seat it is: every seat is one login</small></h2>"#;
        let keys = if let Some(id) = self.identity.filter(|i| i.get("refused").and_then(Value::as_str).is_none()) {
            let word = |k: &str| id.get(k).filter(|v| !v.is_null()).map_or_else(|| NOT_READ.into(), |v| esc(&val_text(v)));
            let refused = match id.get("refused").and_then(Value::as_object) { None => NOT_READ.into(), Some(m) if m.is_empty() => "none".into(), Some(m) => m.iter().map(|(k, v)| format!("{k} {}", val_text(v))).collect::<Vec<_>>().join(", ") };
            // The gate counts in its process (fleetd-seats identity_admin.rs `identity_stats`), so the count starts with it.
            format!("{keys}<dl><dt>A call with no key</dt><dd>{}</dd><dt>Seats enrolled</dt><dd>{}</dd><dt>Calls signed with an enrolled key</dt><dd>{} <small>since fleet&#39;s service last started</small></dd><dt>Refused</dt><dd>{}</dd></dl>", match id.get("mode").and_then(Value::as_str) { Some("enforce") => "is refused".into(), Some("report") => "is let through and counted".into(), Some("off") => "is let through, unchecked".into(), _ => word("mode") }, word("seats_enrolled"), word("proved"), esc(&refused))
        } else {
            format!(r#"{keys}<p class="notice warn">UNKNOWN: {}</p>"#, esc(self.identity.map_or("seat identity stats are not bound to this console", |i| sv(i, "refused"))))
        };
        format!("{keys}{chat}")
    }

    fn rules(&self, query: &Map<String, Value>) -> String {
        let chain = self.chain;
        let state = chain.map_or("ok", |c| sv(c, "state"));
        // A chain that did not read says so first: "no rule changes" is a claim only a read chain can make.
        if state != "ok" {
            return format!(r#"<h2 id="chain">Rule records</h2><p class="notice warn">{}: {}</p>"#, esc(state), esc(chain.map_or("", |c| sv_any(c, &["why", "path"]))));
        }
        if rules_dead(chain, self.clock.now) { return r#"<p class="sub">No rule changes to show for the past 30 days.</p>"#.into(); }
        let det = chain.map_or("", |c| sv(c, "detail"));
        let sub = match chain.and_then(|c| c.get("verified").and_then(Value::as_bool)) { Some(true) => "Each record carries a mark made from the one before it; all of them still match, so none was changed or taken out since.", _ if !det.is_empty() => det, _ => "its links were not checked" };
        // Only the fleet before this one wrote these records; nothing here adds to them.
        let newest = chain.and_then(|c| c.get("newest")).filter(|v| !v.is_null()).map_or_else(|| "Nothing is added to this list any more; its last date was not read. ".into(), |v| format!("Nothing is added to this list any more; the last was written {}. ", self.clock.say(Some(v))));
        let cap_note = chain.and_then(|c| u64_val(c, &["count"])).filter(|&tot| tot as usize > self.chain_recs.len())
            .map_or_else(String::new, |tot| format!("Showing the newest {} of {tot} records. ", self.chain_recs.len()));
        let (win, nav) = row_window(self.chain_recs, query, "chain_page", "/signing", RULES_SHOWN);
        let signer = |r: &Value| sv_any(r, &["attest_by", "by", "actor"]).to_owned();
        let named = win.iter().any(|r| !signer(r).is_empty());
        let body: String = win.iter().map(|r| {
            let rid = r.get("chain_index").filter(|v| !v.is_null()).map_or_else(|| sv(r, "id").to_owned(), |v| format!("#{}", val_text(v)));
            let (rule, by, hash) = (sv_any(r, &["premise_id", "rule"]), esc(&signer(r)), sv_any(r, &["rec_hash", "hash"]));
            let by = if named { format!(r#"<td class="prose" title="{by}" data-l="By">{by}</td>"#) } else { String::new() };
            let ctx = [sv(r, "root"), sv(r, "project")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
            let sh: String = hash.chars().take(12).collect();
            format!(r#"<tr><td class="id">{}</td><td class="prose" title="{}"><span class="id">{}</span><p class="sub">{}</p></td><td class="id" data-l="Op">{}</td>{by}<td class="id" title="{}" data-l="Hash"><code>{}</code></td></tr>"#, esc(&rid), esc(rule), esc(rule), esc(&ctx), esc(sv(r, "op")), esc(hash), esc(&sh))
        }).collect();
        format!(r#"<h2 id="chain">Rule records <small>{cap_note}{newest}{}</small></h2>{nav}<div class="scroll"><table class="chain cols"><tr><th>Record</th><th>Rule</th><th>Op</th>{}<th>Hash</th></tr>{body}</table></div>"#, esc(sub), if named { "<th>By</th>" } else { "" })
    }

    fn log(&self, query: &Map<String, Value>) -> String {
        let receipts = r#"<section id="part-receipts" class="part" data-part="receipts"><h2 id="native-records">Receipts fab kept</h2><p class="sub" data-part-wait>Not read yet; <a href="/signing?part=receipts#native-records">ask for them here</a>.</p></section>"#;
        let title = r#"<h2 id="activity">What happened on this machine <small>newest first; not signed</small></h2>"#;
        let body = match self.events {
            None => r#"<p class="notice warn">UNKNOWN: host activity journal is not bound to this console.</p>"#.to_owned(),
            Some(ev) if sv(ev, "state") != "ok" => format!(r#"<p class="notice warn">{}: {}</p>"#, esc(sv(ev, "state")), esc(sv_any(ev, &["path", "why"]))),
            Some(ev) => {
                let (win, nav) = row_window(rows_of(Some(ev)), query, "activity_page", "/signing", LOG_SHOWN);
                let said = |r| signed::said(self.withheld, r, &["summary"]);
                let col = signed::Column::of("Said", win.iter().map(said));
                let body: String = win.iter().map(|r| format!("<tr>{}</tr>", col.row(vec![format!("<td>{}</td>", self.clock.say(r.get("ts"))), format!(r#"<td><b>{}</b><p class="sub"><code>{}</code></p></td>"#, esc(did(sv(r, "verb"))), esc(sv(r, "target"))), format!("<td>{}</td>", esc(said(r).unwrap_or("nothing was written with it")))], 2).concat())).collect();
                format!(r#"{nav}{}<div class="scroll"><table class="cols"><tr>{}</tr>{body}</table></div>"#, col.line(), col.row(vec!["<th>When</th>", "<th>What</th>", "<th>Said</th>"], 2).concat())
            }
        };
        format!("{title}{body}{receipts}")
    }
}

/// A journal verb as a person would say it; one not listed here is shown as it is written.
fn did(verb: &str) -> &str {
    match verb {
        "store.add" => "wrote down a rule",
        "store.confirm" => "confirmed a rule",
        "store.revise" => "rewrote a rule",
        "store.retag" => "changed a rule's tags",
        "store.gloss" => "shortened a rule",
        "store.retire" => "retired a rule",
        _ => verb,
    }
}

/// The record `?land=` or `?entry=` names; None without either.
fn asked_record(data: &PageData, snap: Option<&Value>, lands: Option<&Value>, query: &Map<String, Value>) -> Option<Value> {
    let (kind, id) = match (qv(query, "land"), qv(query, "entry")) { ("", "") => return None, ("", entry) => ("entry", entry), (land, _) => ("land", land) };
    let named = |state: &str, why: &str| Some(serde_json::json!({"kind": kind, "id": id.chars().take(120).collect::<String>(), "state": state, "why": why}));
    if kind == "land" && !is_hex40(id) { return named("invalid", "a land is named by its forty-character sha"); }
    if kind == "entry" && !id.rsplit_once(':').is_some_and(|(s, n)| is_seat_name(s) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) { return named("invalid", "an entry is named SEAT:NUMBER"); }
    if let Some(bound) = signing_field(data, snap, "record").filter(|r| sv(r, "kind") == kind && sv(r, "id") == id) { return Some(bound.clone()); }
    if kind == "entry" { return named("UNKNOWN", "fresh notary entry read is not bound to this console"); }
    match rows_of(lands).iter().find(|r| sv(r, "sha") == id) { Some(r) => named(sv(r, "state"), sv(r, "why")), None => named("UNKNOWN", "it is not among the newest lands this page reads") }
}

/// The page's sections; the menu's table (crate::navplan) draws them as its one strip.
pub(crate) const SIGNING_TABS: [(&str, &str); 6] = [("now", "Now"), ("agents", "Agents"), ("proves", "What it shows"), ("keys", "Keys and chat"), ("rules", "Rules"), ("log", "Machine log")];

/// The Signing page: the answer and the newest events on one screen, each kind of record behind its own tab, and a named
/// record alone above them.
fn draw_signing(data: &PageData, query: &Map<String, Value>, zone: &Zone, board: bool, hold_s: f64) -> String {
    let raw_rows = rows_slice(data);
    let snap = raw_rows.iter().find(|r| bopt(r, "signing_snapshot"));
    let field = |key: &str| signing_field(data, snap, key);
    let flat: Vec<Value> = raw_rows.iter().filter(|r| !bopt(r, "signing_snapshot")).cloned().collect();
    let chain = field("chain");
    let page = Signing {
        lands: field("lands"), seats: field("seats"), transport: field("transport"), identity: field("identity"), chain, events: field("events"), chat: field("chat"),
        chain_recs: chain.and_then(|c| c.get("records")).and_then(Value::as_array).map_or(&flat[..], Vec::as_slice),
        clock: Clock { now: now_f64(), zone },
        withheld: signed::withheld(data),
        hold_s,
    };
    let asked = asked_record(data, snap, page.lands, query);
    let altered = page.altered(asked.as_ref());
    let red: String = altered.iter().map(|l| look_feed::verdict(look_feed::Mood::Bad, l)).collect();
    if let Some(rec) = asked { return format!("{red}{}{}", draw_signing_record(&rec), crate::navplan::held_strip("signing", "", board)); }
    let tab = look::tab_on(&SIGNING_TABS, query);
    let body = match tab {
        "agents" => draw_signing_agents(page.seats, &page.clock),
        "proves" => page.proves(),
        "keys" => page.keys(),
        "rules" => page.rules(query),
        "log" => page.log(query),
        _ => page.now(!altered.is_empty(), data.facts.get("read_at").filter(|v| !v.is_null())),
    };
    format!("{}{red}{}", crate::navplan::held_strip("signing", tab, board), look::sheet(tab, &body))
}

/// The page as crate::http asks for it, in the reader's zone; `hold_s` is how old a held reading may be and still be the
/// current one.
pub(crate) fn draw_signing_page(data: &PageData, query: &Map<String, Value>, zone: &Zone, board: bool, hold_s: f64) -> String {
    let body = if data.state == "unknown" {
        let why = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable");
        format!(r#"{}<p class="notice warn"><span class="pill warn">UNKNOWN</span> {}</p>"#, crate::navplan::held_strip("signing", if qv(query, "land").is_empty() && qv(query, "entry").is_empty() { look::tab_on(&SIGNING_TABS, query) } else { "" }, board), esc(why))
    } else { draw_signing(data, query, zone, board, hold_s) };
    format!(r#"<section class="panel" data-view="signing">{body}</section>"#)
}

/// `?part=receipts`: what the Machine log tab puts in the place of its holder.
pub(crate) fn receipts_part(data: &PageData) -> String {
    let said = data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("no reason was given");
    format!(r#"<h2 id="native-records">Receipts fab kept</h2><p>{}</p>"#, esc(said))
}

// -- 4. slice ---------------------------------------------------------------------------------

/// A line's newest turns: their number, the ids behind it.
fn turns_fold(row: &Value, ids: &str) -> String {
    match row.get("fired_on").and_then(Value::as_array).map_or(0, |a| a.len().min(5)) {
        0 => esc(ids),
        n => format!("<details><summary>{n} turn{}</summary>{}</details>", if n == 1 { "" } else { "s" }, esc(ids)),
    }
}

fn draw_slice(data: &PageData) -> String {
    let raw = rows_slice(data);
    let facts_val = if data.facts.contains_key("lines") || data.facts.contains_key("record") {
        Some(Value::Object(data.facts.clone()))
    } else {
        None
    };
    let env = data.facts.get("document").filter(|d| d.get("lines").is_some() || sv(d, "state") == "UNKNOWN")
        .or_else(|| (raw.len() == 1).then(|| &raw[0]).filter(|r| r.get("lines").is_some() || sv(r, "state") == "UNKNOWN"))
        .or(facts_val.as_ref());
    fn env_state(e: &Value) -> &str { match sv(e, "state") { "" => sv(e, "record"), s => s } }
    if let Some(e) = env.filter(|e| env_state(e) == "UNKNOWN" && e.get("lines").is_none_or(Value::is_null)) {
        let why = sv(e, "why");
        return format!(r#"<h1>Slice <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">UNKNOWN: {}</p>"#, esc(if why.is_empty() { "unread" } else { why }));
    }
    let lines = env.and_then(|e| e.get("lines")).and_then(Value::as_array).map_or(raw, Vec::as_slice);
    let rows_html: String = lines.iter().map(|r| {
        let text: String = sv(r, "text").chars().take(160).collect();
        let fired = u64_val(r, &["fired"]).unwrap_or(0);
        let fc = u64_val(r, &["observed"]).map_or_else(|| fired.to_string(), |o| format!("{fired} of {o}"));
        let none = || if fired == 0 { "never fired".into() } else { "no turn of it was judged".into() };
        let rc = if let Some(rs) = r.get("right_share") { rs.as_f64().map_or_else(none, |f| format!("{}%", (100.0 * f).round_ties_even() as i64)) }
            else { r.get("right_turns").filter(|v| !v.is_null()).map_or_else(none, val_text) };
        let tc = if let Some(arr) = r.get("fired_on").and_then(Value::as_array) {
            let s: Vec<String> = arr.iter().take(5).map(val_text).filter(|x| !x.is_empty()).collect();
            if s.is_empty() { "-".into() } else { s.join(", ") }
        } else { match sv_any(r, &["newest_turns", "ts"]) { "" => "-".into(), s => s.to_owned() } };
        format!(r#"<tr><td><code>{}</code><p class="sub">{}</p></td><td data-l="Fired">{fc}</td><td data-l="Overridden">{}</td><td data-l="Right turns">{}</td><td data-l="Turns">{}</td></tr>"#, esc(sv(r, "line")), esc(&text), u64_val(r, &["overridden"]).unwrap_or(0), esc(&rc), turns_fold(r, &tc))
    }).collect();
    let head = match env {
        Some(e) if env_state(e) == "observed" => format!("{} observed turns, {} unmeasured", u64_val(e, &["observed_turns"]).unwrap_or(0), u64_val(e, &["unmeasured_turns"]).unwrap_or(0)),
        Some(e) => format!("UNKNOWN: {}", sv(e, "why")),
        None => format!("{} observed turns, 0 unmeasured", lines.iter().filter_map(|r| u64_val(r, &["observed"])).max().unwrap_or(lines.len() as u64)),
    };
    let age = ago_words(page_age_s(data, env).unwrap_or(0));
    format!(r#"<h1>Slice <small>which owner-ruling line fired on which turn; {}; read {age} ago</small></h1><p class="sub">Right turns is measured over the observed turns that fired each line; unmeasured turns are separate turns that named no slice line.</p><div class="scroll"><table class="labelled cols"><tr><th>Line</th><th>Fired</th><th>Overridden</th><th>Right turns</th><th>Newest turns</th></tr>{rows_html}</table></div><p class="same"><span class="cli">Same facts: <code>fleet seat learn slice</code>.</span> A read: the slice is injected at startup only.</p>"#, esc(&head))
}

// -- 5. whispers ------------------------------------------------------------------------------

#[derive(Default)]
struct SeatAgg { turns: u64, last_s: Option<i64>, fired: u64, held: u64, matched: u64, not_matched: u64 }
#[derive(Default)]
struct NoteAgg<'a> { fired: u64, seats: BTreeSet<&'a str>, budget: u64, cap: u64, cooled: u64, matched: u64, not_matched: u64, checked: bool }

fn ids_html(names: &[String], more: u64) -> String {
    if names.is_empty() { return "-".into(); }
    let j = names.iter().map(|n| format!("<code>{}</code>", esc(n))).collect::<Vec<_>>().join(", ");
    if more > 0 { format!("{j} and {more} more") } else { j }
}
/// A note's key read as its title: "prior:ask-first" is "Ask first".
fn note_title(key: &str) -> String {
    let words = key.split_once(':').map_or(key, |k| k.1).replace('-', " ");
    let mut rest = words.chars();
    rest.next().map_or_else(String::new, |first| first.to_uppercase().chain(rest).collect())
}

/// A turn's notes: their number, and their names behind it when there are more than two.
fn notes_html(names: &[String], more: u64) -> String {
    if names.len() < 3 { return ids_html(names, more); }
    format!("<details><summary>{} notes</summary>{}</details>", names.len() as u64 + more, ids_html(names, more))
}
fn str_list(v: Option<&Value>) -> Vec<String> {
    match v { Some(Value::Array(a)) => a.iter().map(val_text).filter(|s| !s.is_empty()).collect(), Some(Value::String(s)) if !s.is_empty() => vec![s.clone()], _ => Vec::new() }
}
fn for_each_str_item<'a>(v: Option<&'a Value>, mut f: impl FnMut(std::borrow::Cow<'a, str>)) {
    match v {
        Some(Value::Array(a)) => {
            for item in a {
                match item {
                    Value::String(s) if !s.is_empty() => f(std::borrow::Cow::Borrowed(s.as_str())),
                    Value::String(_) | Value::Null => {}
                    other => {
                        let s = val_text(other);
                        if !s.is_empty() { f(std::borrow::Cow::Owned(s)); }
                    }
                }
            }
        }
        Some(Value::String(s)) if !s.is_empty() => f(std::borrow::Cow::Borrowed(s.as_str())),
        _ => {}
    }
}

fn draw_whispers(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    // The window is the one the address asks for; the held read's own `hours` (the seat's setting) stands in when the
    // address names none — never a hard 24. An explicit `hours` must win over the held read's: a shorter window is
    // drawn from the one held read and filtered here, so `facts.hours` can name a wider window than the ask.
    let hours_q = qv(query, "hours");
    let has_hours_q = !hours_q.is_empty();
    let hours: i64 = hours_q.parse::<i64>().ok()
        .or_else(|| data.facts.get("hours").and_then(Value::as_i64))
        .unwrap_or(24).clamp(1, 720);
    let sel_seat = qv(query, "seat");
    let sort_key = NOTE_COLUMNS.iter().find_map(|&(k, _)| (k == qv(query, "sort")).then_some(k)).unwrap_or("fired");
    let turns_shown = data.facts.get("turns_shown").and_then(Value::as_u64).unwrap_or(20).clamp(1, 1_000) as usize;
    let on = look::tab_on(&WHISPERS_TABS, query);
    let keep = kept_query(query, &["seats_page", "notes_page", "turns_page"]);
    let strip = navplan::experimental_strip("whispers", "/whispers", navplan::Here { route: "/whispers", on: Some(on), keep: &keep });
    // `tab` rides first so a sort or filter link lands on the section that owns it.
    let link = |seat: &str, h: i64, sort: &str, tab: &str| -> String {
        let mut p = Vec::new();
        if !tab.is_empty() { p.push(format!("tab={tab}")); }
        if !seat.is_empty() { p.push(format!("seat={}", qenc(seat))); }
        p.push(format!("hours={h}"));
        if !sort.is_empty() { p.push(format!("sort={}", qenc(sort))); }
        format!("?{}", p.join("&"))
    };

    let now = now_f64();
    let max_age_s = hours * 3600;
    let need_ago = has_hours_q || matches!(on, "agents" | "turns");
    let (mut all_seats, mut seat_agg, mut note_agg, mut checked_notes) = (
        BTreeSet::<&str>::new(),
        BTreeMap::<&str, SeatAgg>::new(),
        BTreeMap::<std::borrow::Cow<'_, str>, NoteAgg<'_>>::new(),
        BTreeSet::<std::borrow::Cow<'_, str>>::new(),
    );
    let (mut n_given, mut n_none, mut n_held, mut n_checked, mut n_followed) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut turn_count = 0usize;
    let mut turn_idx: Vec<(Option<i64>, &Value)> = Vec::new();

    for row in rows_slice(data) {
        let sname = match sv(row, "seat") { "" => "?", s => s };
        let ago_s = if need_ago {
            row.get("ago_s").and_then(Value::as_f64).map(|x| x.max(0.0) as i64)
                .or_else(|| row.get("t").or_else(|| row.get("ts")).or_else(|| row.get("when")).and_then(stamp_epoch).map(|ep| (now - ep).max(0.0) as i64))
        } else {
            None
        };
        if has_hours_q && ago_s.is_some_and(|a| a > max_age_s) { continue; }
        all_seats.insert(sname);
        if !sel_seat.is_empty() && sname != sel_seat { continue; }

        let fired_val = row.get("fired");
        let note_id = sv_any(row, &["note", "id"]);
        let mut fired_count = 0u64;
        if !note_id.is_empty() && fired_val.is_some_and(Value::is_string) {
            let e = note_agg.entry(std::borrow::Cow::Borrowed(note_id)).or_default();
            e.fired += 1;
            e.seats.insert(sname);
            fired_count = 1;
        } else {
            for_each_str_item(fired_val, |name| {
                let e = note_agg.entry(name).or_default();
                e.fired += 1;
                e.seats.insert(sname);
                fired_count += 1;
            });
            if fired_count == 0 && !note_id.is_empty() {
                let e = note_agg.entry(std::borrow::Cow::Borrowed(note_id)).or_default();
                e.fired += 1;
                e.seats.insert(sname);
                fired_count = 1;
            }
        }
        let mut held_tot = 0u64;
        let withheld_obj = row.get("withheld");
        let n_obj = row.get("n");
        for &why in HELD_KINDS {
            let mut names_len = 0u64;
            for_each_str_item(withheld_obj.and_then(|w| w.get(why)), |name| {
                names_len += 1;
                let e = note_agg.entry(name).or_default();
                match why { "budget" => e.budget += 1, "cap" => e.cap += 1, "cooled" => e.cooled += 1, _ => {} }
            });
            let nt = n_obj.and_then(|n| n.get(why)).and_then(Value::as_u64).unwrap_or(names_len);
            held_tot += nt;
        }
        for_each_str_item(row.get("checked"), |name| { checked_notes.insert(name); });
        let (mut matched_len, mut not_matched_len) = (0u64, 0u64);
        for_each_str_item(row.get("matched"), |name| {
            note_agg.entry(name).or_default().matched += 1;
            matched_len += 1;
        });
        for_each_str_item(row.get("not_matched"), |name| {
            note_agg.entry(name).or_default().not_matched += 1;
            not_matched_len += 1;
        });

        if fired_count == 0 {
            if u64_val(row, &["in_context"]).unwrap_or(0) == 0 { n_none += 1; }
        } else { n_given += 1; }
        n_held += held_tot;
        n_checked += matched_len + not_matched_len;
        n_followed += matched_len;

        let s = seat_agg.entry(sname).or_default();
        s.turns += 1;
        if let Some(a) = ago_s { s.last_s = Some(s.last_s.map_or(a, |p| p.min(a))); }
        s.fired += fired_count; s.held += held_tot; s.matched += matched_len; s.not_matched += not_matched_len;
        turn_count += 1;
        if on == "turns" {
            turn_idx.push((ago_s, row));
        }
    }
    for (name, agg) in &mut note_agg { agg.checked = checked_notes.contains(name); }

    // The seat picker is one select, most-seen first is not promised: the roster order the read gave.
    let age = ago_words(page_age_s(data, None).unwrap_or(0));
    let mut seat_opts = String::from(r#"<option value="">all seats</option>"#);
    for &s in &all_seats {
        let _ = write!(seat_opts, r#"<option value="{}"{}>{}</option>"#, esc(&qenc(s)), if sel_seat == s { " selected" } else { "" }, esc(s));
    }
    let tab_field = if on == "now" { String::new() } else { format!(r#"<input type="hidden" name="tab" value="{}">"#, esc(on)) };
    let controls = format!(
        r#"<form class="find" method="get" action="/whispers">{tab_field}<select name="seat" aria-label="Seat">{seat_opts}</select> <input name="hours" value="{hours}" aria-label="Hours to count"> hours <button type="submit">Show</button></form>"#
    );
    if seat_agg.is_empty() {
        let why = if sel_seat.is_empty() { "No turns recorded in this window." } else { "No turns recorded for this seat in this window." };
        let notice = format!(r#"<p class="notice">{why} The record is written by fleetd at each prompt; nothing is printed into any seat.</p>"#);
        return format!("{strip}<p class=\"meta\">read {age} ago</p>{controls}{}", look::sheet(on, &notice));
    }

    // A count of answers is a number only where something was checked: 0 followed of 0 checks says nothing.
    let checked = |yes: u64, no: u64, n: u64| if yes + no == 0 { "not checked".to_owned() } else { n.to_string() };

    let body = match on {
        "notes" => {
            let mut ranked: Vec<(&str, &NoteAgg<'_>, u64)> = note_agg.iter().map(|(n, a)| (n.as_ref(), a, a.fired.saturating_sub(a.matched + a.not_matched))).collect();
            ranked.sort_by(|a, b| if sort_key == "note" { a.0.cmp(b.0) } else {
                let m = |x: &(&str, &NoteAgg<'_>, u64)| match sort_key { "seats" => x.1.seats.len() as u64, "budget" => x.1.budget, "cap" => x.1.cap, "cooled" => x.1.cooled, "matched" => x.1.matched, "not_matched" => x.1.not_matched, "unknown" => x.2, _ => x.1.fired };
                m(b).cmp(&m(a)).then_with(|| a.0.cmp(b.0))
            });
            let cols_h: String = NOTE_COLUMNS.iter().map(|&(k, t)| format!(r#"<th><a href="{}">{}{}</a></th>"#, esc(&link(sel_seat, hours, k, "notes")), esc(t), if sort_key == k { " &#9662;" } else { "" })).collect();
            let (note_page, notes_nav) = row_window(&ranked, query, "notes_page", "/whispers", 10);
            let notes_rows: String = note_page.iter().map(|(n, a, unk)| {
                let chk = if a.checked { "" } else { r#" <span class="sub">no check</span>"# };
                let act = door.map_or_else(String::new, |_| format!(r#" <a href="{}">change it</a>"#, esc(&crate::owner_forms::href("inject", n))));
                format!("<tr><td><code>{}</code>{chk}{act}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{unk}</td></tr>", esc(n), a.fired, a.seats.len(), a.budget, a.cap, a.cooled, checked(a.matched, a.not_matched, a.matched), checked(a.matched, a.not_matched, a.not_matched))
            }).collect();
            format!(r#"<h2>Notes <small>{}, click a heading to sort</small></h2><div class="scroll"><table class="cols"><tr>{cols_h}</tr>{notes_rows}</table></div>{notes_nav}"#, ranked.len())
        }
        "agents" => {
            let seat_list: Vec<_> = seat_agg.iter().collect();
            let (seat_page, seats_nav) = row_window(&seat_list, query, "seats_page", "/whispers", 10);
            let seats_rows: String = seat_page.iter().map(|(&k, s)| format!("<tr><td>{}</td><td>{}</td><td>{} ago</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>", esc(k), s.turns, s.last_s.map_or_else(|| "-".into(), ago_words), s.fired, s.held, checked(s.matched, s.not_matched, s.matched), checked(s.matched, s.not_matched, s.not_matched))).collect();
            format!(r#"<h2>Agents <small>each seat's share of the window</small></h2><div class="scroll"><table class="cols"><tr><th>Seat</th><th>Turns</th><th>Last turn</th><th>Notes fired</th><th>Notes held back</th><th>Followed</th><th>Not followed</th></tr>{seats_rows}</table></div>{seats_nav}"#)
        }
        "turns" => {
            turn_idx.sort_by_key(|&(ago_s, _)| ago_s.unwrap_or(i64::MAX));
            let (shown_t, turns_nav) = row_window(&turn_idx, query, "turns_page", "/whispers", turns_shown);
            let turns_rows: String = shown_t.iter().map(|&(ago_s, row)| {
                let sname = match sv(row, "seat") { "" => "?", s => s };
                let turn = row.get("turn").filter(|v| !v.is_null()).map_or_else(|| "-".into(), val_text);
                let arrival = match sv_any(row, &["arrival", "woken_by"]) { "" => "-".into(), a => a.to_owned() };
                let fired_disp = str_list(row.get("fired"));
                let note_id = sv_any(row, &["note", "id"]);
                let fired = if !fired_disp.is_empty() { fired_disp } else if !note_id.is_empty() { vec![note_id.to_owned()] } else { Vec::new() };
                let held_p: Vec<String> = HELD_KINDS.iter().filter_map(|&w| {
                    let names = str_list(row.get("withheld").and_then(|o| o.get(w)));
                    if names.is_empty() { return None; }
                    let nt = row.get("n").and_then(|n| n.get(w)).and_then(Value::as_u64).unwrap_or(names.len() as u64);
                    Some(format!("{w}: {}", notes_html(&names, nt.saturating_sub(names.len() as u64))))
                }).collect();
                let when = ago_s.map_or_else(|| "-".into(), |a| format!("{} ago", ago_words(a)));
                format!("<tr><td>{when}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>", esc(sname), esc(&turn), esc(&arrival), notes_html(&fired, 0), if held_p.is_empty() { "-".into() } else { held_p.join("<br>") })
            }).collect();
            format!(r#"<h2>Newest turns <small>{} of {} in the window</small></h2><div class="scroll"><table class="cols"><tr><th>When</th><th>Seat</th><th>Turn</th><th>Woken by</th><th>Fired</th><th>Held back</th></tr>{turns_rows}</table></div>{turns_nav}"#, shown_t.len(), turn_count)
        }
        _ => {
            let mut b = format!(
                r#"<h2>Last {hours} h</h2><div class="scroll"><table class="cols"><tr><th>Turns</th><th>Given notes</th><th>None delivered, none in context</th><th>Held back</th><th>Checked</th><th>Followed</th><th>Not followed</th></tr><tr><td class="num" data-l="Turns">{}</td><td class="num">{}</td><td class="num">{}</td><td class="num">{}</td><td class="num">{}</td><td class="num">{}</td><td class="num">{}</td></tr></table></div>"#,
                turn_count, n_given, n_none, n_held, n_checked, n_followed, n_checked - n_followed
            );
            let top = |rows: &[(&str, &NoteAgg<'_>)], held: bool| -> String {
                rows.iter().take(10).map(|(n, a)| {
                    if held { format!("<li>{} — {} held back (budget {}, cap {}, cooled {})</li>", esc(&note_title(n)), a.budget + a.cap + a.cooled, a.budget, a.cap, a.cooled) }
                    else { format!("<li>{} — {} sent to {} seats</li>", esc(&note_title(n)), a.fired, a.seats.len()) }
                }).collect()
            };
            let mut sent: Vec<(&str, &NoteAgg<'_>)> = note_agg.iter().map(|(n, a)| (n.as_ref(), a)).collect();
            sent.sort_by(|a, b| b.1.fired.cmp(&a.1.fired).then_with(|| a.0.cmp(b.0)));
            let mut heldback: Vec<(&str, &NoteAgg<'_>)> = note_agg.iter().map(|(n, a)| (n.as_ref(), a)).collect();
            heldback.sort_by(|a, b| (b.1.budget + b.1.cap + b.1.cooled).cmp(&(a.1.budget + a.1.cap + a.1.cooled)).then_with(|| a.0.cmp(b.0)));
            let _ = write!(b, "<h2>Most sent <small>top 10 of {} notes fired</small></h2><ul class=\"lines\">{}</ul>", note_agg.len(), top(&sent, false));
            let _ = write!(b, "<h2>Most held back <small>top 10</small></h2><ul class=\"lines\">{}</ul>", top(&heldback, true));
            b
        }
    };
    let unplaced = data.facts.get("checks_unplaced").and_then(Value::as_u64).filter(|n| *n > 0)
        .map_or_else(String::new, |n| format!(" {n} more checks belong to turns older than this window."));
    let checked_word = if checked_notes.len() == 1 { "1 note was checked".to_owned() } else { format!("{} notes were checked", checked_notes.len()) };
    let footer = format!(
        r#"<p class="sub">Held back: <b>budget</b> means the turn already carried its most notes; <b>cap</b> means a lane&#39;s count or the turn&#39;s size limit was reached; <b>cooled</b> means the seat heard it a few turns ago. Followed: the seat&#39;s next few tool calls did what the note says. {checked_word} in this window (setting <code>inject.fire_checks</code>); every other reads not checked.{unplaced}</p><p class="same cli">Same facts: <code>?format=json</code> on this page. No CLI verb prints them yet.</p>"#,
    );
    format!("{strip}<p class=\"meta\">read {age} ago</p>{controls}{}{footer}", look::sheet(on, &body))
}
