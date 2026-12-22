//! HTML renderers for the final six console pages (`sessions`, `settings`,
//! `signing`, `slice`, `whispers`, `work`) with `"read X ago"` `<h1>` headings.
//!
//! Pure renderers over `PageData`: zero filesystem reads, HTML escaping via `render::escape_into`,
//! honest `UNKNOWN` when backing data is absent/unread, and owner write controls only on `door`.

use crate::backing::PageData;
use crate::pages_b2::{arr_field, bopt, now_epoch as now_f64, qenc, qv, row_window, same_cli, sv, sv_any, unknown_panel, val_str as val_text};
use crate::render::{ago_words, esc, utc_ymdhm};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const OFF_KEYS: &[&str] = &["compaction.fold_auto", "compaction.fold_seat_words"];
const HTML_ROWS_SHOWN: usize = 60;
const SETTINGS_ROWS_SHOWN: usize = 200;
const SETTINGS_PAGE_SIZE: usize = 40;
const WORK_ROWS_SHOWN: usize = 100;
const LANDS_SHOWN: usize = 10;
const JOBS_SHOWN: usize = 5;

const SELF_STRENGTH: &str = "self-signed only: the box's owner could have rewritten this";
const SIGNED_STRENGTH: &str = "unaltered and from this box";
const NO_RECORD: &str = "no record";
const NOT_YET: &str = "not recorded yet";
const SIGNING_LIMIT: &str = "A signature shows that a record was not altered after it was written. It does not show that the work was right, safe or approved.";
const LIMITS: &[&str] = &[
    "A record says what one box saw and that the record is still as it was written. It does not say the work was right, harmless or approved.",
    "A seat's record of its tool calls holds what a model asked to run and what came back to it; what a command then did on the machine is the machine's own record (a job's), which names its job id.",
    "A record counts for someone outside only from the moment someone else first held a piece of it. Today every copy another box holds belongs to the same owner as the box it watches, and every seat runs as the same login, so these records show nothing yet to an outsider.",
];
const STAGES: &[(&str, &str)] = &[("building", "Being built"), ("review", "In review"), ("landed", "Landed, waiting for its check"), ("todo", "To do")];
const NOTE_COLUMNS: &[(&str, &str)] = &[
    ("note", "Note"), ("fired", "Fired"), ("seats", "Seats"), ("budget", "Held: budget"), ("cap", "Held: cap"),
    ("cooled", "Held: cooled"), ("matched", "Followed"), ("not_matched", "Not followed"), ("unknown", "Unknown"),
];
const HELD_KINDS: &[&str] = &["budget", "cap", "cooled"];

pub(crate) fn draw(page_key: &str, data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let title = match page_key {
        "settings" => "Settings", "signing" => "Signing",
        "slice" => "Slice", "whispers" => "Whispers", "work" => "Work", _ => page_key,
    };
    if data.state == "unknown" {
        return unknown_panel(page_key, title, data);
    }
    let body = match page_key {
        "settings" => draw_settings(data, door, query),
        "signing" => draw_signing(data, query),
        "slice" => draw_slice(data),
        "whispers" => draw_whispers(data, door, query),
        "work" => draw_work(data, door, query),
        _ => String::new(),
    };
    format!(r#"<section class="panel" data-view="{}">{body}</section>"#, esc(page_key))
}

/// `/sessions`, whose launch tray holds at most `tray_max` sessions (`console.tray_max`).
pub(crate) fn draw_sessions_page(data: &PageData, door: Option<&str>, query: &Map<String, Value>, tray_max: usize) -> String {
    if data.state == "unknown" {
        return unknown_panel("sessions", "Sessions", data);
    }
    let body = draw_sessions(data, door, query, tray_max);
    format!(r#"<section class="panel" data-view="sessions">{body}</section>"#)
}

fn stamp_epoch(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok().or_else(|| UtcTimestamp::parse_iso_utc(s.trim()).map(UtcTimestamp::as_unix_f64)),
        _ => None,
    }
}
fn utc_hm(v: &Value) -> String {
    let Some(ep) = stamp_epoch(v).filter(|x| x.is_finite()) else { return "?".into(); };
    let (y, m, d, h, mi) = utc_ymdhm(ep.floor() as i64);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}Z")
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

fn draw_sessions(data: &PageData, door: Option<&str>, query: &Map<String, Value>, tray_max: usize) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let doc_state = sv(doc, "state");
    if !doc_state.is_empty() && doc_state != "ok" {
        let why = sv_any(doc, &["why", "error"]);
        return format!(r#"<h1>Sessions</h1><p class="notice warn">The session catalog could not be read: {}. Nothing is known about the sessions until it answers.</p>{}"#, esc(if why.is_empty() { doc_state } else { why }), same_cli(&["fleet sessions"]));
    }
    let all_rows = doc_array(data, &["sessions", "rows"]);
    let (q, all, synthetic) = (qv(query, "q"), qv(query, "all") == "1", qv(query, "synthetic") == "1");
    let needle = q.to_ascii_lowercase();
    let mut held = Vec::new();
    for sid in qv(query, "tray").split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !held.iter().any(|x| x == sid) && held.len() < tray_max { held.push(sid.to_owned()); }
    }
    let listed: Vec<&Value> = all_rows.iter().filter(|r| synthetic || !bopt(r, "synthetic")).collect();
    let synthetic_hidden = if synthetic { 0 } else { all_rows.len().saturating_sub(listed.len()) };
    let matching: Vec<&Value> = listed.iter().copied().filter(|r| needle.is_empty() || ["title", "cwd", "project", "id", "session", "harness"].iter().any(|&k| r.get(k).map(val_text).is_some_and(|s| s.to_ascii_lowercase().contains(&needle)))).collect();
    let mut hmap: BTreeMap<String, usize> = BTreeMap::new();
    for r in &listed { let h = sv(r, "harness"); *hmap.entry(if h.is_empty() { "?".into() } else { h.to_owned() }).or_insert(0) += 1; }
    let mut h_list: Vec<(String, usize)> = hmap.into_iter().collect();
    h_list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let now = now_f64();
    let elided = matching.len().saturating_sub(HTML_ROWS_SHOWN);
    let shown = &matching[..matching.len().min(HTML_ROWS_SHOWN)];
    let mut rows_html = String::new();
    for r in shown {
        let (sid, cwd, proj, harness) = (sv_any(r, &["id", "session"]), sv(r, "cwd"), sv(r, "project"), sv(r, "harness"));
        let title = match sv(r, "title") { "" => "(untitled)", t => t };
        let ago = r.get("updated_at").or_else(|| r.get("updated")).or_else(|| r.get("ts")).and_then(stamp_epoch).map_or_else(|| "?".into(), |at| ago_words((now - at) as i64));
        let size = u64_val(r, &["messages", "message_count"]).map_or_else(
            || match sv(r, "size") { "" => "?".into(), s => s.to_owned() },
            |m| format!("{m} messages, {}", u64_val(r, &["bytes", "size_bytes"]).map_or_else(|| "?".into(), size_words)),
        );
        let add = if sid.is_empty() { String::new() } else if held.iter().any(|x| x == sid) { r#"<span class="pill ok">in the tray</span>"#.into() } else {
            let mut next = held.clone(); next.push(sid.to_owned());
            let mut btn = format!(r#"<a class="pill" href="{}">+ tray</a>"#, esc(&tray_href(&next, q, all, synthetic)));
            if let Some(d) = door.filter(|_| matches!(harness, "claude" | "codex")) {
                btn.push_str(&format!(r#" <a class="pill" href="{}">re-home or optimize</a>"#, esc(&format!("{d}forms?session={}", qenc(sid)))));
            }
            btn
        };
        let short_id: String = sid.chars().take(8).collect();
        rows_html.push_str(&format!(
            r#"<tr><td>{}</td><td>{}<p class="sub">{}</p></td><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code> {add}</td></tr>"#,
            esc(&ago), esc(title), esc(cwd), esc(if proj.is_empty() { "-" } else { proj }), esc(if harness.is_empty() { "?" } else { harness }), esc(&size), esc(&short_id)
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
    let note = if elided > 0 {
        let base = tray_href(&held, q, all, synthetic);
        let sep = if base.contains('?') { "&" } else { "?" };
        format!(r#"<p class="sub">The newest {} of {} matching sessions are drawn; the whole list is the agent view (<a href="{}{sep}format=json">?format=json</a>) or <code>fleet sessions</code>.</p>"#, shown.len(), matching.len(), esc(&base))
    } else { String::new() };
    let table = if rows_html.is_empty() { format!(r#"<p class="sub">No sessions match.</p>{note}"#) } else { format!(r#"<div class="scroll"><table class="cols"><tr><th>Updated</th><th>Title</th><th>Project</th><th>Harness</th><th>Size</th><th>Id</th></tr>{rows_html}</table></div>{note}"#) };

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
        let joined = held.iter().map(|s| qenc(s)).collect::<Vec<_>>().join(",");
        let go = door.map_or_else(
            || format!(r#"<p class="notice">{}<span class="cli"> Each line, with --go, opens its pane from a terminal.</span></p>"#, crate::pages_b2::READS_ONLY),
            |d| format!(r#"<p><a class="button" href="{}">Open them on your door, one pane each</a></p>"#, esc(&format!("{d}?tray={joined}"))),
        );
        format!(r#"<h2>Launch tray <small>{} session{} to resume together. Bookmark this page to keep the set. <a href="{}">Empty it</a></small></h2>{go}<div class="nodes">{cards}</div>"#, held.len(), if held.len() == 1 { "" } else { "s" }, esc(&tray_href(&[], q, all, synthetic)))
    };
    let scope = if all { "every session the catalog holds:" } else { "the newest" };
    let age = ago_words(page_age_s(data, None).unwrap_or(0));
    format!(
        r#"<h1>Sessions <small>{scope} {}, read {age} ago</small></h1>{panel}{form}<div class="chips">{chips}</div>{table}<p class="sub">One row per session. A session resumed in another folder keeps a transcript in each; the old console listed each transcript, so its count can read higher. A summarizer&#39;s session is hidden unless you show it.</p><p class="notice">Inside-transcript search, reading a transcript and moving a session are not here yet.</p>{}"#,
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
            out.push(SettingRow { key: k.to_owned(), value: r.get("value").cloned().unwrap_or(Value::Null), source: if src.is_empty() { "default".into() } else { src.to_owned() }, doc: sv(r, "doc").to_owned() });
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
const BOOT_MODE_GRANT: &str = "seats.manage";

fn setting_change(door: Option<&str>, key: &str) -> String {
    match door {
        None => String::new(),
        Some(_) if key == BOOT_MODE_KEY => format!("Use fleet settings set ({BOOT_MODE_GRANT} required)"),
        Some(d) => format!(r#"<a href="{}">change</a>"#, esc(&format!("{d}?setting={}", qenc(key)))),
    }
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
            show_pauses: product == "fleet" && shown.iter().any(|r| OFF_KEYS.contains(&r.key.as_str())), shown, prefixes,
        }
    } else {
        let product = if qv(query, "product") == "fab" { "fab" } else { "fleet" };
        let mut entries = extract_settings(data.facts.get("document").unwrap_or(&Value::Null), product);
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        let keys_n = entries.len() as u64;
        let changed_n = entries.iter().filter(|e| e.source != "default").count() as u64;
        let show_pauses = product == "fleet" && entries.iter().any(|r| OFF_KEYS.contains(&r.key.as_str()));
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
    let (whole, eff_door) = (view.shown.len() <= 5, (view.product == "fleet").then_some(door).flatten());
    let (page_rows, nav) = row_window(&view.shown, query, "page", "/settings", SETTINGS_PAGE_SIZE);
    let rows_html: String = page_rows.iter().map(|row| {
        let doc_t = if whole || row.doc.chars().count() <= 140 { row.doc.clone() } else { format!("{} ...", row.doc.chars().take(140).collect::<String>()) };
        let act = if view.product == "fleet" && OFF_KEYS.contains(&row.key.as_str()) { "Settings grant required".into() }
            else { setting_change(eff_door, &row.key) };
        let val_cell = if row.key == "judge.outward_allowed" {
            render_outward_allowed_cell(&row.value, &row.source)
                .unwrap_or_else(|| format!("<code>{}</code>", esc(&short_json(&row.value, 160))))
        } else {
            format!("<code>{}</code>", esc(&short_json(&row.value, 160)))
        };
        format!(r#"<tr><td><code>{}</code><p class="sub">{}</p></td><td>{val_cell}</td><td>{}</td><td>{act}</td></tr>"#, esc(&row.key), esc(&doc_t), esc(&row.source))
    }).collect();
    let chips: String = view.prefixes.iter().map(|(k, n)| {
        if view.product == "fleet" {
            format!(r#"<a class="pill" href="?q={}.">{} {n}</a>"#, esc(&qenc(k)), esc(k))
        } else {
            format!(r#"<a class="pill" href="?product={}&amp;q={}.">{} {n}</a>"#, view.product, esc(&qenc(k)), esc(k))
        }
    }).collect();
    let age = ago_words(page_age_s(data, None).unwrap_or(0));
    let head = format!(
        r#"<h1>Settings <small>{}: {} keys, {} not at their default, read {age} ago</small> <a class="pill" href="?product={other}">{other}</a></h1><form class="find"><input type="hidden" name="product" value="{}"><input name="q" value="{}" placeholder="Find a setting" aria-label="Find a setting"></form>"#,
        view.product, view.keys_n, view.changed_n, view.product, esc(view.q)
    );
    let title = if view.q.is_empty() { "Not at their default".into() } else { format!("{} match {}", view.matched_n, esc(view.q)) };
    let table = if rows_html.is_empty() { r#"<p class="sub">None.</p>"#.into() } else { format!(r#"{nav}<div class="scroll"><table class="cols"><tr><th>Key</th><th>Value</th><th>Source</th><th></th></tr>{rows_html}</table></div>"#) };
    let more = if view.matched_n > view.shown.len() as u64 { format!(r#"<p class="sub">{} more: narrow the search.</p>"#, view.matched_n - view.shown.len() as u64) } else { String::new() };
    let how = if eff_door.is_some() { esc("Each key's change link opens your door, which sets it as you and keeps a receipt; a key that steers authority it keeps for its own confirm, and says so.") }
        else if view.product == "fleet" { crate::pages_b2::READS_ONLY.into() }
        else { esc("Fab's keys are read here; your door does not change them yet.") };
    let pauses = if view.show_pauses {
        format!(
            r#"<p class="sub">Autofold pauses expire on read (Settings grant required). To pause autofold, use a seat with the settings grant and name the deadline, reason and duty holder. Keep other entries when setting seat words.</p>{}"#,
            same_cli(&["fleet settings set compaction.fold_auto false --until 30m --because WHY --held-by seatconfig.auto_compact_enabled", "fleet settings set compaction.fold_seat_words SEAT:auto=off --until 30m --because WHY --held-by seatconfig.auto_compact_enabled"])
        )
    } else { String::new() };
    let (gcmd, scmd) = (format!("{} settings get KEY", view.product), format!("{} settings set KEY VALUE --because WHY", view.product));
    let boot = if view.product == "fleet" { boot_return_section(data, eff_door) } else { String::new() };
    format!(r#"{head}{boot}<h2>{title}</h2>{table}{more}<details><summary>By area</summary><div class="chips">{chips}</div></details><p class="sub">{}</p>{}{pauses}"#, how, same_cli(&[&gcmd, &scmd]))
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
    let order_act = setting_change(door, ORDER_KEY);
    let batch_act = setting_change(door, BATCH_KEY);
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
            r#"<table class="cols"><tr><td><code>{BOOT_MODE_KEY}</code></td><td>{mode_cell}</td></tr><tr><td><code>{ORDER_KEY}</code></td><td>{order_cell} {order_act}</td></tr><tr><td><code>{BATCH_KEY}</code></td><td>{batch_cell} {batch_act}</td></tr></table>"#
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
        let done = if done_at.is_null() { String::new() } else { format!(" read {}", esc(&val_text(&done_at))) };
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
            r#"<div class="scroll"><table class="cols"><tr><th>Seat</th><th>Action</th><th>Why</th></tr>{rows_html}</table></div><p class="sub">Last boot return{done}{summary}.{omitted}</p>"#
        )
    };
    format!(
        r#"<h2>Boot return</h2>{knobs}{progress}<p class="sub">Changing the mode requires {BOOT_MODE_GRANT}. Use <code>fleet settings set {BOOT_MODE_KEY} auto|manual --because WHY</code>. {edit_note}</p>"#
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
    let mut said = format!("<p><b>{}</b>{}</p>", esc(st), if !why.is_empty() && st != NO_RECORD { format!(": {}", esc(why)) } else { String::new() });
    if !sv(rec, "line").is_empty() { said.push_str(&format!(r#"<p class="sub">{}</p>"#, esc(sv(rec, "line")))); }
    let body = if let Some(vals) = rec.get("values").filter(|v| !v.is_null()) { format!(r#"<pre class="txt">{}</pre>"#, esc(&serde_json::to_string_pretty(vals).unwrap_or_default())) }
        else if !sv(rec, "text").is_empty() { format!(r#"<pre class="txt">{}</pre>"#, esc(sv(rec, "text"))) } else { String::new() };
    let cli = match sv(rec, "command") { "" => String::new(), c => same_cli(&[c]) };
    format!(r#"<div class="notice"><h2 id="record">Record <small>{} {}, read now</small></h2>{said}{body}{cli}<p class="sub"><a href="/signing">Back to every record</a></p></div>"#, esc(kind), esc(&id))
}

fn draw_signing_agents(seats: Option<&Value>) -> String {
    let title = r#"<h2 id="agents">What your agents did <small>last 24 hours, from each seat&#39;s record of its tool calls</small></h2>"#;
    let Some(seats) = seats else { return format!(r#"{title}<p class="notice warn">UNKNOWN: seat notary logs are not bound to this console.</p>"#); };
    match sv(seats, "state") {
        "no reader" => return format!(r#"{title}<p>Not recorded yet. Each seat&#39;s record of its tool calls is read by <code>fleet notary digest SEAT</code>, which is not in this release yet; this section fills in when it is.</p>"#),
        "reading" => return format!(r#"{title}<p class="sub">Not read yet: {}.</p>"#, esc(match sv(seats, "why") { "" => "reading", w => w })),
        "ok" => {}
        other => return format!(r#"{title}<p class="notice warn">{}: {}</p>"#, esc(other), esc(sv(seats, "why"))),
    }
    let rows = seats.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if rows.is_empty() {
        return format!(r#"{title}<p>Not recorded yet. No seat keeps a record of its tool calls yet ({} with a model proxy). A seat starts one when named in <code>notary.seats</code> (proxy <code>notary.enabled</code> or hook-recorded <code>notary/notary.jsonl</code>).</p>"#, u64_val(seats, &["proxied"]).unwrap_or(0));
    }
    let cards: String = rows.iter().map(|row| {
        let (seat, qs, d) = (sv(row, "seat"), qenc(sv(row, "seat")), row.get("digest").unwrap_or(&Value::Null));
        if d.get("calls").is_none() {
            let msg = match sv(d, "line") { "" => match row.get("status").map_or("", |s| sv(s, "line")) { "" => "no digest", l => l }, l => l };
            return format!(r#"<div class="seatcard" id="seat-{}"><b>{}</b><p class="sub">{}</p></div>"#, esc(seat), esc(seat), esc(msg));
        }
        let span = match (d.get("first").filter(|v| !v.is_null()), d.get("last").filter(|v| !v.is_null())) {
            (Some(f), Some(l)) => { let (fs, ls) = (val_text(f), val_text(l)); format!("entries {} to {}", link_n(&fs, &format!("/signing?entry={qs}:{fs}#record")), link_n(&ls, &format!("/signing?entry={qs}:{ls}#record"))) }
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
        let kinds = if kp.is_empty() { "none".into() } else { kp.join(", ") };
        let (failed, secrets, worth, jobs) = (arr_field(d, "failed"), arr_field(d, "touching_secrets"), arr_field(d, "worth"), arr_field(d, "jobs"));
        let worth_h = if worth.is_empty() { "<p>Worth a look: none by the sorter&#39;s rules.</p>".into() } else {
            let items: String = worth.iter().map(|c| {
                let seq = val_text(c.get("seq").unwrap_or(&Value::Null));
                let mut fl: Vec<String> = c.get("flags").and_then(Value::as_array).map(|a| a.iter().map(val_text).collect()).unwrap_or_default();
                if sv(c, "kind") == "network" { fl.push("network".into()); }
                if bopt(c, "failed") { fl.push("refused or failed".into()); }
                format!(r#"<li>entry {} <code>{}</code> {} <span class="sub">({})</span></li>"#, link_n(&seq, &format!("/signing?entry={qs}:{seq}#record")), esc(sv(c, "tool")), esc(&clip(sv(c, "text"), 140)), esc(&fl.join(", ")))
            }).collect();
            format!("<p>Worth a look:</p><ul>{items}</ul>")
        };
        let jobs_h = if jobs.is_empty() { String::new() } else {
            let sh = &jobs[..jobs.len().min(JOBS_SHOWN)];
            let named: String = sh.iter().map(|p| {
                let (seq, job) = p.as_array().map(|a| (a.first().map_or_else(String::new, val_text), a.get(1).map_or_else(String::new, val_text))).unwrap_or_default();
                format!(r#"<li>entry {} ran as job <code>{}</code></li>"#, link_n(&seq, &format!("/signing?entry={qs}:{seq}#record")), esc(&job))
            }).collect();
            let more = jobs.len().saturating_sub(sh.len());
            let mp = if more > 0 { format!(r#"<p class="sub">and {} more, each named in the record by its entry number.</p>"#, count_commas(more as u64)) } else { String::new() };
            format!("<p>{} of these calls ran as a job on this machine, which keeps its own record of what the job then did; the newest {}:</p><ul>{named}</ul>{mp}", count_commas(jobs.len() as u64), sh.len())
        };
        format!(
            r#"<div class="seatcard" id="seat-{}"><b>{}</b><p>In the last 24 hours this seat&#39;s agents asked to run <b>{}</b> things, and <b>{}</b> results came back. <span class="sub">{span}</span></p><ul><li>What they asked for: {}</li><li>Nothing was blocked: every call is recorded, and none is blocked.</li><li>Results that say the call was refused or failed: <b>{}</b>{}</li><li>Calls that touched a key or environment file: <b>{}</b>{}</li></ul>{worth_h}{jobs_h}<p class="sub">The kinds, the flags and &quot;worth a look&quot; are a sorter&#39;s opinion (plain rules, then the local embedder); the entry numbers and what they hold are the record.</p></div>"#,
            esc(seat), esc(seat), count_commas(u64_val(d, &["calls"]).unwrap_or(0)), count_commas(u64_val(d, &["results"]).unwrap_or(0)), esc(&kinds),
            count_commas(failed.len() as u64), if failed.is_empty() { String::new() } else { format!(": entries {}", entry_links(seat, failed)) },
            count_commas(secrets.len() as u64), if secrets.is_empty() { String::new() } else { format!(": entries {}", entry_links(seat, secrets)) }
        )
    }).collect();
    format!("{title}<div>{cards}</div>")
}

fn draw_signing_kinds(lands: Option<&Value>, seats: Option<&Value>, transport: Option<&Value>, chat: Option<&Value>, chain: Option<&Value>, chain_count: usize) -> String {
    let mut rows: Vec<(String, String, String, String, String, String, String)> = Vec::new();
    if let Some(l) = lands.filter(|l| matches!(sv(l, "state"), "ok" | "unchecked")) {
        let lr = l.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        let (alt, chk) = (lr.iter().filter(|r| sv(r, "state") == "altered").count(), lr.iter().filter(|r| sv(r, "state") == "unaltered").count());
        let (st, sub) = if lr.is_empty() { (NO_RECORD.into(), "the push hook keeps no receipt here now".into()) }
            else if sv(l, "state") == "unchecked" { (format!("{NOT_YET} as a checked receipt"), "the push hook keeps these; the check is not in this release yet".into()) }
            else { (if chk > 0 { SELF_STRENGTH } else if alt > 0 { "ALTERED" } else { "not checked" }.into(), format!("{chk} receipts read as the hook wrote them")) };
        let since = l.get("oldest").filter(|v| !v.is_null()).map_or_else(|| NO_RECORD.into(), |v| format!("{} (older ones are pruned)", utc_hm(v)));
        rows.push(("Changes that landed".into(), link_n(&lr.len().to_string(), "#lands"), esc(&st), esc(&sub), esc(&since), "none: no other box holds them".into(), if sv(l, "state") == "ok" { alt.to_string() } else { "not checked".into() }));
    } else {
        rows.push(("Changes that landed".into(), NO_RECORD.into(), esc(lands.map_or("not bound", |l| sv(l, "state"))), esc(lands.map_or("land receipts are not bound here", |l| sv(l, "why"))), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
    }
    let srows = seats.filter(|s| sv(s, "state") == "ok").and_then(|s| s.get("rows")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if !srows.is_empty() {
        for r in srows {
            let (seat, st) = (sv(r, "seat"), r.get("status").unwrap_or(&Value::Null));
            let words = match sv_any(st, &["check", "line"]) { "" => "no check run", w => w };
            let head = st.get("witnessed_seq").filter(|v| !v.is_null()).map_or_else(|| "none".into(), |w| { let ws = val_text(w); format!("entry {} at {}", link_n(&ws, &format!("/signing?entry={}:{ws}#record", qenc(seat))), esc(&utc_hm(st.get("witnessed_at").unwrap_or(&Value::Null)))) });
            let cnt = st.get("entries").filter(|v| !v.is_null()).map_or_else(|| NO_RECORD.into(), |e| link_n(&val_text(e), &format!("#seat-{seat}")));
            let ch = if r.get("rc").and_then(Value::as_i64) == Some(1) || words.contains("ALTERED") { "1" } else if r.get("rc").and_then(Value::as_i64) == Some(0) { "0" } else { "not checked" };
            rows.push((format!("{}&#39;s record of its tool calls", esc(seat)), cnt, esc(words), format!("box {}", esc(sv(r, "box"))), r.get("begins").filter(|v| !v.is_null()).map_or_else(|| NO_RECORD.into(), utc_hm), head, ch.into()));
        }
    } else {
        rows.push(("Seats&#39; records of their tool calls".into(), NOT_YET.into(), NOT_YET.into(), "no seat keeps a record of its tool calls yet".into(), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
    }
    rows.push(("Paid test runs".into(), NOT_YET.into(), NOT_YET.into(), format!(r#"fleet keeps no receipt for a paid test run yet; when kept here it reads &quot;{}&quot;"#, esc(SIGNED_STRENGTH)), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
    let chat_rows = chat.and_then(|c| if sv(c, "state") == "reading" { Some("reading".into()) } else { c.get("rows").map(val_text) }).unwrap_or_else(|| "0".into());
    if let Some(tr) = transport.filter(|t| t.get("refused").is_none()) {
        let last = tr.get("lines").and_then(Value::as_array).and_then(|a| a.last()).map(val_text).unwrap_or_else(|| "UNKNOWN".into());
        rows.push(("Chat messages".into(), link_n(&chat_rows, "/chat"), "not checked as a whole history".into(), format!("the census reads: {}", esc(&last)), NO_RECORD.into(), "none: no other box holds them".into(), r#"<span class="cli">see <code>fleet chat verify</code></span>"#.into()));
    } else {
        rows.push(("Chat messages".into(), link_n(&chat_rows, "/chat"), "not read".into(), esc(transport.map_or("chat.transport is not bound here", |t| sv(t, "refused"))), NO_RECORD.into(), NO_RECORD.into(), "not checked".into()));
    }
    let ver = chain.and_then(|c| c.get("verified").and_then(Value::as_bool));
    let cw = match ver { Some(false) => "ALTERED", Some(true) => "no signature: the links are unbroken, and anyone who can write this file could rebuild them", None => "links unbroken through the last complete record" };
    rows.push(("Rule records".into(), link_n(&chain_count.to_string(), "#chain"), esc(cw), "a hash chain with no key in it".into(), chain.and_then(|c| c.get("oldest")).filter(|v| !v.is_null()).map_or_else(|| NO_RECORD.into(), utc_hm), "none: no other box holds it".into(), if ver == Some(false) { "1".into() } else { "0".into() }));
    let body: String = rows.into_iter().map(|(n, c, st, sub, since, hd, ch)| format!(r#"<tr><td class="prose"><b>{n}</b></td><td class="id">{c}</td><td class="prose"><b>{st}</b><p class="sub">{sub}</p></td><td>{since}</td><td>{hd}</td><td>{ch}</td></tr>"#)).collect();
    format!(r#"<h2 id="records">What can be checked <small>each kind of record fleet keeps, and how far its check goes</small></h2><div class="scroll"><table class="cols"><tr><th class="prose">Record</th><th class="id">How many</th><th class="prose">What its check shows</th><th>Kept since</th><th>Last held by another box</th><th>Changed since</th></tr>{body}</table></div>"#)
}

fn draw_signing_lands(lands: Option<&Value>) -> String {
    let Some(lands) = lands else { return r#"<h2 id="lands">Changes that landed</h2><p class="notice warn">UNKNOWN: land receipts are not bound to this console.</p>"#.into(); };
    let state = sv(lands, "state");
    if !matches!(state, "ok" | "unchecked") {
        return format!(r#"<h2 id="lands">Changes that landed</h2><p class="notice warn">{}: {}</p>"#, esc(if state.is_empty() { "UNKNOWN" } else { state }), esc(sv(lands, "why")));
    }
    let all_rows = lands.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let shown = &all_rows[..all_rows.len().min(LANDS_SHOWN)];
    let table = if shown.is_empty() { format!("<p>{NO_RECORD}: the push hook keeps no receipt here now.</p>") } else {
        let body: String = shown.iter().map(|r| {
            let (sha, st) = (sv(r, "sha"), sv(r, "state"));
            let short: String = sha.chars().take(12).collect();
            let saw = match st {
                "unaltered" => { let reds = u64_val(r, &["reds"]).unwrap_or(0); format!("{}, {} of {} selected modules ran, {reds} red{}", esc(sv(r, "verdict")), u64_val(r, &["ran"]).unwrap_or(0), u64_val(r, &["selected"]).unwrap_or(0), if reds == 1 { "" } else { "s" }) }
                "unchecked" => "&mdash;".into(), "unreadable" => "could not be read; open the change for the reason".into(), _ => esc(sv(r, "why")),
            };
            let rec = match st { "unaltered" => "self-signed only", "altered" => "ALTERED", "unchecked" => NOT_YET, "absent" => NO_RECORD, "unreadable" => "not read", o => o };
            format!(r#"<tr><td>{}</td><td title="{}"><code>{}</code></td><td class="prose">{saw}</td><td class="id">{}</td></tr>"#, esc(&utc_hm(r.get("at").unwrap_or(&Value::Null))), esc(sha), link_n(&short, &format!("/signing?land={sha}#record")), esc(rec))
        }).collect();
        format!(r#"<div class="scroll"><table class="cols"><tr><th>When</th><th>Change</th><th class="prose">Test run it saw</th><th class="id">Record</th></tr>{body}</table></div>"#)
    };
    let recent_h = lands.get("recent").and_then(Value::as_array).filter(|a| !a.is_empty()).map_or_else(String::new, |recent| {
        let missing = recent.iter().filter(|r| sv(r, "receipt") == NO_RECORD).count();
        let body: String = recent.iter().map(|r| {
            let (sha, rcpt) = (sv(r, "sha"), sv(r, "receipt"));
            let short: String = sha.chars().take(12).collect();
            let chg = if rcpt != NO_RECORD { link_n(&short, &format!("/signing?land={sha}#record")) } else { esc(&short) };
            let lbl = match rcpt { "unaltered" => "receipt kept", "altered" => "ALTERED", "unchecked" => "receipt kept, not recorded yet as checked", o => o };
            format!(r#"<tr><td>{}</td><td title="{}"><code>{chg}</code></td><td class="id">{}</td></tr>"#, esc(&utc_hm(r.get("ts").unwrap_or(&Value::Null))), esc(sha), esc(lbl))
        }).collect();
        format!(r#"<h3>The newest lands and their receipts <small>{missing} of {} with {NO_RECORD}</small></h3><div class="scroll"><table class="cols"><tr><th>Landed</th><th>Change</th><th>Receipt</th></tr>{body}</table></div>"#, recent.len())
    });
    let self_n = if shown.iter().any(|r| sv(r, "state") == "unaltered") { format!(" Each receipt read as unaltered is {}.", esc(SELF_STRENGTH)) } else { String::new() };
    format!(r#"<h2 id="lands">Changes that landed <small>the newest {} of {}, each with the test run it saw</small></h2><p class="sub">Each says which tree the pre-push test run saw, which modules it chose and ran, and what it found. The machine that ran it is not a field of these records, so it is not named.{self_n}</p>{table}{recent_h}"#, shown.len(), all_rows.len())
}

fn draw_signing(data: &PageData, query: &Map<String, Value>) -> String {
    let raw_rows = rows_slice(data);
    let snap = raw_rows.iter().find(|r| bopt(r, "signing_snapshot"));
    let (lands, seats, transport, identity, chain, events, chat) = (
        signing_field(data, snap, "lands"), signing_field(data, snap, "seats"), signing_field(data, snap, "transport"),
        signing_field(data, snap, "identity"), signing_field(data, snap, "chain"), signing_field(data, snap, "events"), signing_field(data, snap, "chat"),
    );
    let query_rec = if !qv(query, "land").is_empty() {
        let land = qv(query, "land");
        if !is_hex40(land) { Some(serde_json::json!({"kind": "land", "id": land.chars().take(80).collect::<String>(), "state": "invalid", "why": "a land is named by its forty-character sha"})) }
        else { Some(lands.and_then(|l| l.get("rows")).and_then(Value::as_array).and_then(|a| a.iter().find(|r| sv(r, "sha") == land)).map_or_else(|| serde_json::json!({"kind": "land", "id": land, "state": "UNKNOWN", "why": "fresh notary read is not bound to this console"}), |r| serde_json::json!({"kind": "land", "id": land, "state": sv(r, "state"), "why": sv(r, "why")}))) }
    } else if !qv(query, "entry").is_empty() {
        let entry = qv(query, "entry");
        if entry.rsplit_once(':').is_some_and(|(s, n)| is_seat_name(s) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            let bound = signing_field(data, snap, "record")
                .filter(|r| sv(r, "kind") == "entry" && sv(r, "id") == entry);
            if bound.is_some() {
                None
            } else {
                Some(serde_json::json!({"kind": "entry", "id": entry, "state": "UNKNOWN", "why": "fresh notary entry read is not bound to this console"}))
            }
        } else { Some(serde_json::json!({"kind": "entry", "id": entry.chars().take(80).collect::<String>(), "state": "invalid", "why": "an entry is named SEAT:NUMBER"})) }
    } else { None };
    let record = query_rec.as_ref().or_else(|| signing_field(data, snap, "record"));

    let mut altered = Vec::new();
    let lrows = lands.and_then(|l| l.get("rows")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if let Some(rec) = record.filter(|r| sv(r, "kind") == "land" && sv(r, "state") == "altered") {
        let rid = sv(rec, "id");
        if !lrows.iter().any(|r| sv(r, "sha") == rid && sv(r, "state") == "altered") {
            let short: String = rid.chars().take(12).collect();
            altered.push(format!("Land receipt for {} is <b>ALTERED</b>: its fresh read no longer matches what the push hook wrote ({}).", link_n(&short, &format!("/signing?land={rid}#record")), esc(sv(rec, "why"))));
        }
    }
    for row in lrows.iter().filter(|r| sv(r, "state") == "altered") {
        let sha = sv(row, "sha");
        let short: String = sha.chars().take(12).collect();
        altered.push(format!("Land receipt for {} is <b>ALTERED</b>: it no longer matches what the push hook wrote ({}).", link_n(&short, &format!("/signing?land={sha}#record")), esc(sv(row, "why"))));
    }
    for row in seats.and_then(|s| s.get("rows")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice) {
        let words = sv_any(row.get("status").unwrap_or(&Value::Null), &["check", "line"]);
        if row.get("rc").and_then(Value::as_i64) == Some(1) || words.contains("ALTERED") {
            let said = words.strip_prefix("ALTERED").map_or(words, |s| s.trim_start_matches([' ', ':']));
            altered.push(format!("{}&#39;s record of its tool calls is <b>ALTERED</b>: {}", esc(sv(row, "seat")), esc(said)));
        }
    }
    if let Some(ch) = chain.filter(|c| sv(c, "state") == "ok" && c.get("verified").and_then(Value::as_bool) == Some(false)) {
        altered.push(format!("The premise chain is <b>ALTERED</b>: {}", esc(sv(ch, "detail"))));
    }

    let mut parts: String = altered.iter().map(|l| format!(r#"<p class="notice warn">{l}</p>"#)).collect();
    parts.push_str(&format!(r#"<p class="notice">{}</p>"#, esc(SIGNING_LIMIT)));
    if let Some(rec) = record { parts.push_str(&draw_signing_record(rec)); }
    parts.push_str(&draw_signing_agents(seats));

    let flat_chain: Vec<Value> = raw_rows.iter().filter(|r| !bopt(r, "signing_snapshot")).cloned().collect();
    let chain_recs = chain.and_then(|c| c.get("records")).and_then(Value::as_array).map_or(&flat_chain[..], Vec::as_slice);
    let chain_count = chain.and_then(|c| u64_val(c, &["count"])).map_or(chain_recs.len(), |n| n as usize);
    parts.push_str(&draw_signing_kinds(lands, seats, transport, chat, chain, chain_count));
    parts.push_str(&format!(r#"<h2 id="limits">What this does not show</h2><div class="notice">{}</div>"#, LIMITS.iter().map(|s| format!("<p>{}</p>", esc(s))).collect::<String>()));
    parts.push_str(&draw_signing_lands(lands));

    if let Some(tr) = transport.filter(|t| t.get("refused").is_none()) {
        let lh: String = ["lines", "notes"].iter().flat_map(|&k| tr.get(k).and_then(Value::as_array).into_iter().flatten()).map(|i| format!(r#"<p class="notice">{}</p>"#, esc(&val_text(i)))).collect();
        parts.push_str(&format!(r#"<h2 id="transport">Chat messages <small>the chat transport&#39;s own count</small></h2>{lh}"#));
    } else {
        parts.push_str(&format!(r#"<h2 id="transport">Chat messages <small>the chat transport&#39;s own count</small></h2><p class="notice warn">UNKNOWN: {}</p>"#, esc(transport.map_or("chat.transport is not bound to this console", |t| sv(t, "refused")))));
    }
    if let Some(id) = identity.filter(|i| i.get("refused").and_then(Value::as_str).is_none()) {
        let ref_s = id.get("refused").and_then(Value::as_object).map(|m| m.iter().map(|(k, v)| format!("{k} {}", val_text(v))).collect::<Vec<_>>().join(", ")).filter(|s| !s.is_empty()).unwrap_or_else(|| "none".into());
        parts.push_str(&format!(r#"<h2 id="identity">Seat keys <small>which key a caller could read, not which seat it is: every seat is one login</small></h2><dl><dt>Mode</dt><dd>{}</dd><dt>Seats enrolled</dt><dd>{}</dd><dt>Calls signed with an enrolled key</dt><dd>{}</dd><dt>Refused</dt><dd>{}</dd></dl>"#, esc(&val_text(id.get("mode").unwrap_or(&Value::Null))), esc(&val_text(id.get("seats_enrolled").unwrap_or(&Value::Null))), esc(&val_text(id.get("proved").unwrap_or(&Value::Null))), esc(&ref_s)));
    } else {
        parts.push_str(&format!(r#"<h2 id="identity">Seat keys <small>which key a caller could read, not which seat it is: every seat is one login</small></h2><p class="notice warn">UNKNOWN: {}</p>"#, esc(identity.map_or("seat identity stats are not bound to this console", |i| sv(i, "refused")))));
    }

    let cstate = chain.map_or("ok", |c| sv(c, "state"));
    if cstate == "ok" {
        let ver = chain.and_then(|c| c.get("verified").and_then(Value::as_bool)).unwrap_or(true);
        let det = chain.map_or("", |c| sv(c, "detail"));
        let sub = if ver { "links re-hashed whole when the file changes; no key, so anyone who can write the file could rebuild it" } else { det };
        let (win, nav) = row_window(chain_recs, query, "chain_page", "/signing", 10);
        let body: String = win.iter().map(|r| {
            let rid = r.get("chain_index").filter(|v| !v.is_null()).map_or_else(|| sv(r, "id").to_owned(), |v| format!("#{}", val_text(v)));
            let (rule, by, hash) = (sv_any(r, &["premise_id", "rule"]), sv_any(r, &["attest_by", "by", "actor"]), sv_any(r, &["rec_hash", "hash"]));
            let ctx = [sv(r, "root"), sv(r, "project")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
            let sh: String = hash.chars().take(12).collect();
            format!(r#"<tr><td class="id">{}</td><td class="prose" title="{}"><span class="id">{}</span><p class="sub">{}</p></td><td class="id">{}</td><td class="seat" title="{}">{}</td><td class="id" title="{}"><code>{}</code></td></tr>"#, esc(&rid), esc(rule), esc(rule), esc(&ctx), esc(sv(r, "op")), esc(by), esc(by), esc(hash), esc(&sh))
        }).collect();
        let warn = if ver || det.is_empty() { String::new() } else { format!(r#"<p class="notice warn">{}</p>"#, esc(det)) };
        parts.push_str(&format!(r#"<h2 id="chain">Rule records <small>{}</small></h2>{nav}{warn}<div class="scroll"><table class="chain cols"><tr><th>Record</th><th>Rule</th><th>Op</th><th>By</th><th>Hash</th></tr>{body}</table></div>"#, esc(sub)));
    } else {
        parts.push_str(&format!(r#"<h2 id="chain">Rule records</h2><p class="notice warn">{}: {}</p>"#, esc(cstate), esc(chain.map_or("", |c| sv_any(c, &["why", "path"])))));
    }
    parts.push_str(r#"<section id="part-receipts" class="part" data-part="receipts"><h2 id="native-records">Receipts fab kept <small>as fab answered them; this page checks nothing about them</small></h2><p class="sub" data-part-wait>Asking fab for them now; <a href="/signing?part=receipts#native-records">read them here</a> if they do not appear.</p></section>"#);

    if let Some(ev) = events {
        if sv(ev, "state") != "ok" {
            parts.push_str(&format!(r#"<h2 id="activity">What happened on this machine</h2><p class="notice warn">{}: {}</p>"#, esc(sv(ev, "state")), esc(sv_any(ev, &["path", "why"]))));
        } else {
            let erows = ev.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            let (win, nav) = row_window(erows, query, "activity_page", "/signing", 10);
            let now = now_f64();
            let body: String = win.iter().map(|r| {
                let when = r.get("ts").and_then(stamp_epoch).map_or_else(|| "?".into(), |at| format!("{} ago", ago_words((now - at) as i64)));
                format!(r#"<tr><td>{}</td><td><b>{}</b><p class="sub"><code>{}</code></p></td><td>{}</td></tr>"#, esc(&when), esc(sv(r, "verb")), esc(sv(r, "target")), esc(sv(r, "summary")))
            }).collect();
            parts.push_str(&format!(r#"<h2 id="activity">What happened on this machine <small>newest first; not signed</small></h2>{nav}<div class="scroll"><table class="cols"><tr><th>When</th><th>What</th><th>Said</th></tr>{body}</table></div>"#));
        }
    } else {
        parts.push_str(r#"<h2 id="activity">What happened on this machine <small>newest first; not signed</small></h2><p class="notice warn">UNKNOWN: host activity journal is not bound to this console.</p>"#);
    }

    let age = page_age_s(data, snap).map_or_else(|| "reading behind this page".into(), |s| format!("read {} ago", ago_words(s)));
    format!(
        r#"<h1>Signing <small>what fleet&#39;s records show and what they do not; {age}</small></h1>{parts}{}"#,
        same_cli(&["fleet notary SHA --json", "fleet notary status SEAT", "fleet notary digest SEAT", "fleet chat transport status", "fleet chat verify", "fleet premise-check ID", "fab records list"])
    )
}

// -- 4. slice ---------------------------------------------------------------------------------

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
        let rc = if let Some(rs) = r.get("right_share") { rs.as_f64().map_or_else(|| "UNKNOWN".into(), |f| format!("{}%", (100.0 * f).round_ties_even() as i64)) }
            else { r.get("right_turns").filter(|v| !v.is_null()).map_or_else(|| "UNKNOWN".into(), val_text) };
        let tc = if let Some(arr) = r.get("fired_on").and_then(Value::as_array) {
            let s: Vec<String> = arr.iter().take(5).map(val_text).filter(|x| !x.is_empty()).collect();
            if s.is_empty() { "-".into() } else { s.join(", ") }
        } else { match sv_any(r, &["newest_turns", "ts"]) { "" => "-".into(), s => s.to_owned() } };
        format!(r#"<tr><td><code>{}</code><p class="sub">{}</p></td><td data-l="Fired">{fc}</td><td data-l="Overridden">{}</td><td data-l="Right turns">{}</td><td data-l="Turns">{}</td></tr>"#, esc(sv(r, "line")), esc(&text), u64_val(r, &["overridden"]).unwrap_or(0), esc(&rc), esc(&tc))
    }).collect();
    let head = match env {
        Some(e) if env_state(e) == "observed" => format!("{} observed turns, {} unmeasured", u64_val(e, &["observed_turns"]).unwrap_or(0), u64_val(e, &["unmeasured_turns"]).unwrap_or(0)),
        Some(e) => format!("UNKNOWN: {}", sv(e, "why")),
        None => format!("{} observed turns, 0 unmeasured", lines.iter().filter_map(|r| u64_val(r, &["observed"])).max().unwrap_or(lines.len() as u64)),
    };
    let age = ago_words(page_age_s(data, env).unwrap_or(0));
    format!(r#"<h1>Slice <small>which owner-ruling line fired on which turn; {}; read {age} ago</small></h1><div class="scroll"><table class="labelled cols"><tr><th>Line</th><th>Fired</th><th>Overridden</th><th>Right turns</th><th>Newest turns</th></tr>{rows_html}</table></div><p class="same"><span class="cli">Same facts: <code>fleet seat learn slice</code>.</span> A read: the slice is injected at startup only.</p>"#, esc(&head))
}

// -- 5. whispers ------------------------------------------------------------------------------

#[derive(Default)]
struct SeatAgg { turns: u64, last_s: Option<i64>, fired: u64, held: u64, matched: u64, not_matched: u64 }
#[derive(Default)]
struct NoteAgg { fired: u64, seats: BTreeSet<String>, budget: u64, cap: u64, cooled: u64, matched: u64, not_matched: u64, checked: bool }

fn ids_html(names: &[String], more: u64) -> String {
    if names.is_empty() { return "-".into(); }
    let j = names.iter().map(|n| format!("<code>{}</code>", esc(n))).collect::<Vec<_>>().join(", ");
    if more > 0 { format!("{j} and {more} more") } else { j }
}
fn str_list(v: Option<&Value>) -> Vec<String> {
    match v { Some(Value::Array(a)) => a.iter().map(val_text).filter(|s| !s.is_empty()).collect(), Some(Value::String(s)) if !s.is_empty() => vec![s.clone()], _ => Vec::new() }
}

fn draw_whispers(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let explicit_h = !qv(query, "hours").is_empty();
    let hours: i64 = qv(query, "hours").parse::<i64>().unwrap_or(24).clamp(1, 720);
    let sel_seat = qv(query, "seat");
    let sort_key = NOTE_COLUMNS.iter().find_map(|&(k, _)| (k == qv(query, "sort")).then_some(k)).unwrap_or("fired");
    let link = |seat: &str, h: i64, sort: &str| -> String {
        let mut p = Vec::new();
        if !seat.is_empty() { p.push(format!("seat={}", qenc(seat))); }
        p.push(format!("hours={h}"));
        if !sort.is_empty() { p.push(format!("sort={}", qenc(sort))); }
        format!("?{}", p.join("&"))
    };

    let now = now_f64();
    let (mut all_seats, mut seat_agg, mut note_agg, mut checked_notes) = (BTreeSet::new(), BTreeMap::<String, SeatAgg>::new(), BTreeMap::<String, NoteAgg>::new(), BTreeSet::new());
    struct TurnRow { ago_s: Option<i64>, seat: String, turn: String, arrival: String, fired: Vec<String>, withheld: BTreeMap<String, (Vec<String>, u64)> }
    let mut turns = Vec::new();

    for row in rows_slice(data) {
        let sname = match sv(row, "seat") { "" => "?", s => s };
        let ago_s = row.get("ago_s").and_then(Value::as_f64).map(|x| x.max(0.0) as i64)
            .or_else(|| row.get("t").or_else(|| row.get("ts")).or_else(|| row.get("when")).and_then(stamp_epoch).map(|ep| (now - ep).max(0.0) as i64));
        if explicit_h && ago_s.is_some_and(|a| a > hours * 3600) { continue; }
        all_seats.insert(sname.to_owned());
        if !sel_seat.is_empty() && sname != sel_seat { continue; }

        let fired_disp = str_list(row.get("fired"));
        let note_id = sv_any(row, &["note", "id"]);
        let fired_notes = if !note_id.is_empty() && row.get("fired").is_some_and(Value::is_string) { vec![note_id.to_owned()] }
            else if !fired_disp.is_empty() { fired_disp.clone() } else if !note_id.is_empty() { vec![note_id.to_owned()] } else { Vec::new() };
        let (mut withheld, mut held_tot) = (BTreeMap::new(), 0u64);
        for &why in HELD_KINDS {
            let names = str_list(row.get("withheld").and_then(|w| w.get(why)));
            let nt = row.get("n").and_then(|n| n.get(why)).and_then(Value::as_u64).unwrap_or(names.len() as u64);
            held_tot += nt;
            for name in &names {
                let e = note_agg.entry(name.clone()).or_default();
                match why { "budget" => e.budget += 1, "cap" => e.cap += 1, "cooled" => e.cooled += 1, _ => {} }
            }
            if !names.is_empty() { withheld.insert(why.to_owned(), (names.clone(), nt.saturating_sub(names.len() as u64))); }
        }
        for name in str_list(row.get("checked")) { checked_notes.insert(name); }
        let (matched, not_matched) = (str_list(row.get("matched")), str_list(row.get("not_matched")));
        for name in &fired_notes { let e = note_agg.entry(name.clone()).or_default(); e.fired += 1; e.seats.insert(sname.to_owned()); }
        for name in &matched { note_agg.entry(name.clone()).or_default().matched += 1; }
        for name in &not_matched { note_agg.entry(name.clone()).or_default().not_matched += 1; }

        let s = seat_agg.entry(sname.to_owned()).or_default();
        s.turns += 1;
        if let Some(a) = ago_s { s.last_s = Some(s.last_s.map_or(a, |p| p.min(a))); }
        s.fired += fired_notes.len() as u64; s.held += held_tot; s.matched += matched.len() as u64; s.not_matched += not_matched.len() as u64;
        turns.push(TurnRow {
            ago_s, seat: sname.to_owned(), turn: row.get("turn").filter(|v| !v.is_null()).map_or_else(|| "-".into(), val_text),
            arrival: match sv_any(row, &["arrival", "woken_by"]) { "" => "-".into(), a => a.to_owned() },
            fired: if fired_disp.is_empty() { fired_notes } else { fired_disp }, withheld,
        });
    }
    for (name, agg) in &mut note_agg { agg.checked = checked_notes.contains(name); }
    turns.sort_by_key(|t| t.ago_s.unwrap_or(i64::MAX));

    let mut chips = format!(r#"<a class="pill{}" href="{}">all seats</a>"#, if sel_seat.is_empty() { " ok" } else { "" }, esc(&link("", hours, sort_key)));
    for s in &all_seats { chips.push_str(&format!(r#"<a class="pill{}" href="{}">{}</a>"#, if sel_seat == s { " ok" } else { "" }, esc(&link(s, hours, sort_key)), esc(s))); }
    let age = ago_words(page_age_s(data, None).unwrap_or(0));
    let head = format!(r#"<h1>Whispers <small>which notes reached each seat in the last {hours} h, and which were held back; read {age} ago</small></h1><form class="find"><input type="hidden" name="seat" value="{}"><input name="hours" value="{hours}" aria-label="Hours to count"> hours</form><div class="chips">{chips}</div>"#, esc(sel_seat));
    if seat_agg.is_empty() {
        return format!(r#"{head}<p class="notice">No turns recorded in this window. The record is written by fleetd at each prompt; nothing is printed into any seat.</p>"#);
    }

    let seats_rows: String = seat_agg.iter().map(|(k, s)| format!("<tr><td>{}</td><td>{}</td><td>{} ago</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>", esc(k), s.turns, s.last_s.map_or_else(|| "-".into(), ago_words), s.fired, s.held, s.matched, s.not_matched)).collect();
    let seats_h = format!(r#"<h2>Seats</h2><div class="scroll"><table class="cols"><tr><th>Seat</th><th>Turns</th><th>Last turn</th><th>Notes fired</th><th>Notes held back</th><th>Followed</th><th>Not followed</th></tr>{seats_rows}</table></div>"#);

    let mut ranked: Vec<(&String, &NoteAgg, u64)> = note_agg.iter().map(|(n, a)| (n, a, a.fired.saturating_sub(a.matched + a.not_matched))).collect();
    ranked.sort_by(|a, b| if sort_key == "note" { a.0.cmp(b.0) } else {
        let m = |x: &(&String, &NoteAgg, u64)| match sort_key { "seats" => x.1.seats.len() as u64, "budget" => x.1.budget, "cap" => x.1.cap, "cooled" => x.1.cooled, "matched" => x.1.matched, "not_matched" => x.1.not_matched, "unknown" => x.2, _ => x.1.fired };
        m(b).cmp(&m(a)).then_with(|| a.0.cmp(b.0))
    });
    let cols_h: String = NOTE_COLUMNS.iter().map(|&(k, t)| format!(r#"<th><a href="{}">{}{}</a></th>"#, esc(&link(sel_seat, hours, k)), esc(t), if sort_key == k { " &#9662;" } else { "" })).collect();
    let notes_rows: String = ranked.iter().map(|(n, a, unk)| {
        let chk = if a.checked { "" } else { r#" <span class="sub">no check</span>"# };
        let act = door.map_or_else(String::new, |d| format!(r#" <a href="{}">act on it</a>"#, esc(&format!("{d}forms?inject={}", qenc(n)))));
        format!("<tr><td><code>{}</code>{chk}{act}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{unk}</td></tr>", esc(n), a.fired, a.seats.len(), a.budget, a.cap, a.cooled, a.matched, a.not_matched)
    }).collect();
    let notes_h = format!(r#"<h2>Notes <small>{}, click a heading to sort</small></h2><div class="scroll"><table class="cols"><tr>{cols_h}</tr>{notes_rows}</table></div>"#, ranked.len());

    let shown_t = &turns[..turns.len().min(50)];
    let turns_rows: String = shown_t.iter().map(|t| {
        let when = t.ago_s.map_or_else(|| "-".into(), |a| format!("{} ago", ago_words(a)));
        let held_p: Vec<String> = HELD_KINDS.iter().filter_map(|&w| t.withheld.get(w).map(|(ns, m)| format!("{w}: {}", ids_html(ns, *m)))).collect();
        format!("<tr><td>{when}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>", esc(&t.seat), esc(&t.turn), esc(&t.arrival), ids_html(&t.fired, 0), if held_p.is_empty() { "-".into() } else { held_p.join("<br>") })
    }).collect();
    let turns_h = format!(r#"<h2>Newest turns <small>{} of {} in the window</small></h2><div class="scroll"><table class="cols"><tr><th>When</th><th>Seat</th><th>Turn</th><th>Woken by</th><th>Fired</th><th>Held back</th></tr>{turns_rows}</table></div>"#, shown_t.len(), turns.len());
    format!(r#"{head}{seats_h}{notes_h}{turns_h}<p class="sub">Held back: <b>budget</b> means the turn already carried its most notes; <b>cap</b> means a lane&#39;s count or the turn&#39;s size limit was reached; <b>cooled</b> means the seat heard it a few turns ago. Followed: the seat&#39;s next few tool calls did what the note says. Only {} notes have a check so far (setting <code>inject.fire_checks</code>); every other fire reads unknown. Basic: this is the first version, built to tune when each note fires.</p><p class="same cli">Same facts: <code>?format=json</code> on this page. No CLI verb prints them yet.</p>"#, checked_notes.len())
}

// -- 6. work ----------------------------------------------------------------------------------

fn task_stage(r: &Value) -> &'static str {
    let raw = r.get("stage").and_then(|s| s.as_str().or_else(|| s.as_array().and_then(|a| a.first()).and_then(Value::as_str))).unwrap_or("");
    match if raw.is_empty() { sv_any(r, &["state", "status"]) } else { raw } {
        "building" | "in_progress" | "active" | "claimed" | "wip" => "building",
        "review" | "in_review" | "pr" | "proposed" => "review",
        "landed" | "merged" | "checking" => "landed",
        _ => "todo",
    }
}
fn task_prio(r: &Value) -> u64 { sv(r, "priority").strip_prefix('P').and_then(|s| s.parse().ok()).unwrap_or(9) }

fn draw_work(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let doc = data.facts.get("document").and_then(Value::as_object).unwrap_or(&data.facts);
    let doc_str = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("");
    let doc_st = doc_str("state");
    if !doc_st.is_empty() && doc_st != "ok" {
        return format!(r#"<h1>Work</h1><p class="notice warn">{}: {}</p>{}"#, esc(doc_st), esc(doc_str("why")), same_cli(&["fab task list --all-projects"]));
    }
    let (q, wanted_label, lineage_on) = (qv(query, "q"), qv(query, "label"), qv(query, "lineage") == "1");
    let needle = q.to_ascii_lowercase();
    let raw_tasks = doc_array(data, &["tasks", "rows"]);
    let has_native = raw_tasks.iter().any(|r| sv_any(r, &["id", "task"]).starts_with("task/") && sv(r, "project") == "fleet");
    let matches_f = |r: &Value| -> bool {
        (wanted_label.is_empty() || r.get("labels").and_then(Value::as_array).is_some_and(|a| a.iter().any(|l| l.as_str() == Some(wanted_label))))
            && (needle.is_empty() || sv_any(r, &["title", "what"]).to_ascii_lowercase().contains(&needle) || sv_any(r, &["id", "task"]).to_ascii_lowercase().contains(&needle))
    };
    let (mut current, mut exceptions) = (Vec::new(), Vec::new());
    let mut lineage: Vec<&Value> = doc.get("lineage").and_then(Value::as_array).map_or(&[][..], Vec::as_slice).iter().filter(|r| matches_f(r)).collect();
    for r in raw_tasks.iter().filter(|r| matches_f(r)) {
        let id = sv_any(r, &["id", "task"]);
        let is_lin = bopt(r, "lineage") || bopt(r, "retired")
            || !sv(r, "verdict").is_empty() || !sv(r, "successor").is_empty() || (has_native && !(id.starts_with("task/") && matches!(sv(r, "project"), "" | "fleet")));
        if is_lin { lineage.push(r); } else if sv(r, "priority") == "P3" { exceptions.push(r); } else { current.push(r); }
    }

    let shown = if lineage_on { &lineage } else { &current };
    let buckets: Vec<(&str, &str, Vec<&Value>)> = STAGES.iter().map(|&(k, l)| {
        let mut ms: Vec<&Value> = shown.iter().copied().filter(|r| task_stage(r) == k).collect();
        ms.sort_by(|a, b| task_prio(a).cmp(&task_prio(b)).then_with(|| {
            let ta = a.get("updated_at").or_else(|| a.get("last_updated")).and_then(stamp_epoch).unwrap_or(0.0);
            let tb = b.get("updated_at").or_else(|| b.get("last_updated")).and_then(stamp_epoch).unwrap_or(0.0);
            tb.total_cmp(&ta)
        }));
        (k, l, ms)
    }).collect();
    let tiles: String = buckets.iter().map(|(k, l, ms)| {
        let cls = if *k == "review" && !ms.is_empty() { "tile warn" } else { "tile" };
        format!(r##"<a class="{cls}" href="#{k}" data-home-key="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">open tasks</span></a>"##, esc(l), esc(l), ms.len())
    }).collect();
    let wh = if wanted_label.is_empty() { "/work".into() } else { format!("/work?label={}", qenc(wanted_label)) };
    let lh = if wanted_label.is_empty() { "?lineage=1".into() } else { format!("?lineage=1&label={}", qenc(wanted_label)) };
    let chips = format!(r#"<a class="pill{}" href="{}">current ledger {}</a><a class="pill{}" href="{}">Lineage (read-only) {}</a>"#, if lineage_on { "" } else { " ok" }, esc(&wh), current.len(), if lineage_on { " ok" } else { "" }, esc(&lh), lineage.len());

    let now = now_f64();
    let label_pill = |lbl: &str, open: u64, oldest_s: Option<i64>| {
        let cls = if lbl == wanted_label { " ok" } else if open > 0 { " warn" } else { "" };
        let tail = oldest_s.map_or_else(String::new, |o| format!(", oldest {}", ago_words(o)));
        format!(r#"<a class="pill{cls}" href="?label={}">{} {open} open{tail}</a>"#, esc(&qenc(lbl)), esc(lbl))
    };
    let label_pills: String = if let Some(arr) = doc.get("labels").and_then(Value::as_array) {
        arr.iter().map(|row| label_pill(sv(row, "label"), u64_val(row, &["open"]).unwrap_or(0), row.get("oldest_s").and_then(Value::as_f64).map(|x| x as i64))).collect()
    } else {
        let mut by_l: BTreeMap<String, (u64, Option<i64>)> = BTreeMap::new();
        for r in &current {
            let age_o = r.get("ts").and_then(stamp_epoch).map(|ep| (now - ep).max(0.0) as i64);
            for l in arr_field(r, "labels").iter().filter_map(Value::as_str) {
                let e = by_l.entry(l.to_owned()).or_insert((0, None));
                e.0 += 1;
                if let Some(a) = age_o { e.1 = Some(e.1.map_or(a, |p| p.max(a))); }
            }
        }
        by_l.into_iter().map(|(lbl, (open, old))| label_pill(&lbl, open, old)).collect()
    };
    let labels_h = if label_pills.is_empty() { String::new() } else { format!(r#"<div class="chips">{label_pills}</div>"#) };
    let form = format!(r#"<form class="find"><input type="hidden" name="lineage" value="{}"><input type="hidden" name="label" value="{}"><input name="q" value="{}" placeholder="Find a task" aria-label="Find a task"></form>"#, if lineage_on { "1" } else { "" }, esc(wanted_label), esc(q));

    let mut parts = String::new();
    // Tasks that name no project need no column of dashes.
    let by_project = buckets.iter().any(|(_, _, ms)| ms.iter().any(|r| !sv(r, "project").is_empty()));
    for (k, l, ms) in &buckets {
        if ms.is_empty() { continue; }
        let cap = &ms[..ms.len().min(WORK_ROWS_SHOWN)];
        let (head, body) = if lineage_on {
            ("<tr><th>Task</th><th>What</th><th>Project</th><th>Verdict</th><th>Successor</th></tr>", cap.iter().map(|r| {
                let (id, proj, verd, succ) = (sv_any(r, &["id", "task"]), match sv(r, "project") { "" => "-", p => p }, match sv(r, "verdict") { "" => "no verdict", v => v }, sv(r, "successor"));
                format!(r#"<tr><td class="id" title="{}"><code>{}</code></td><td class="prose">{}</td><td class="project" title="{}">{}</td><td class="prose">{}</td><td class="id" title="{}">{}</td></tr>"#, esc(id), esc(id), esc(sv_any(r, &["title", "what"])), esc(proj), esc(proj), esc(verd), esc(succ), esc(succ))
            }).collect::<String>())
        } else {
            (if by_project { "<tr><th>Task</th><th>What</th><th>Who</th><th>Project</th></tr>" } else { "<tr><th>Task</th><th>What</th><th>Who</th></tr>" }, cap.iter().map(|r| {
                let (id, who, proj) = (sv_any(r, &["id", "task"]), sv_any(r, &["owner", "who", "seat"]), match sv(r, "project") { "" => "-", p => p });
                let mut lnk = String::new();
                if let Some(d) = door.filter(|_| !id.is_empty()) {
                    lnk.push_str(&format!(r#" <a href="{}">read or comment</a>"#, esc(&format!("{d}forms?task={}", qenc(id)))));
                    if !who.is_empty() { lnk.push_str(&format!(r#" <a href="{}">force move</a>"#, esc(&format!("{d}forms?force={}", qenc(id))))); }
                }
                let wd = if who.is_empty() { "nobody yet" } else { who };
                format!(r#"<tr><td class="id" title="{}"><code>{}</code><p class="sub">{}{lnk}</p></td><td class="prose">{}</td><td class="seat" title="{}">{}</td>{}</tr>"#, esc(id), esc(id), esc(sv(r, "priority")), esc(sv_any(r, &["title", "what"])), esc(wd), esc(wd),
                    if by_project { format!(r#"<td class="project" title="{}">{}</td>"#, esc(proj), esc(proj)) } else { String::new() })
            }).collect::<String>())
        };
        let more = if ms.len() > cap.len() { format!(r#"<p class="sub">{} more: pick a project or search.</p>"#, ms.len() - cap.len()) } else { String::new() };
        parts.push_str(&format!(r#"<h2 id="{k}">{} <small>{}</small></h2><div class="scroll"><table class="cols">{head}{body}</table></div>{more}"#, esc(l), ms.len()));
    }
    if !lineage_on && !exceptions.is_empty() {
        let exc: String = exceptions.iter().take(WORK_ROWS_SHOWN).map(|r| {
            let (id, wd) = (sv_any(r, &["id", "task"]), match sv_any(r, &["owner", "who", "seat"]) { "" => "nobody yet", w => w });
            format!(r#"<tr><td class="id" title="{}"><code>{}</code></td><td class="prose">{}</td><td class="seat" title="{}">{}</td></tr>"#, esc(id), esc(id), esc(sv_any(r, &["title", "what"])), esc(wd), esc(wd))
        }).collect();
        parts.push_str(&format!(r#"<h2 id="p3">P3 <small>{}, apart from the count</small></h2><div class="scroll"><table class="cols"><tr><th>Task</th><th>What</th><th>Who</th></tr>{exc}</table></div>"#, exceptions.len()));
    }
    let notes: String = doc.get("notes").and_then(Value::as_array).into_iter().flatten().map(|n| {
        let s = val_text(n);
        format!(r#"<p class="{}">{}</p>"#, if s.contains("UNKNOWN") { "notice warn" } else { "notice" }, esc(&s))
    }).collect();
    let headline = doc.get("gate").and_then(Value::as_u64).map_or_else(|| esc(match doc_str("gate_why") { "" => "the verdict record did not read", w => w }), |g| format!("{g} open on the gate"));
    let age = ago_words(page_age_s(data, None).unwrap_or(0));
    format!(
        r#"<h1>Work <small>{headline}, read {age} ago</small></h1>{notes}<div class="tiles">{tiles}</div>{form}<div class="chips">{chips}</div>{labels_h}{}<p class="notice">Basic: the current fleet ledger, native task rows. P3 is listed apart from the count. Old ledgers are Lineage (read-only), with the verdict and the successor, and are not To do. The headline is the goal gate&#39;s ledger number. Closed tasks are not shown here yet; lanes are on <a href="/lanes">Lanes</a> and lands on <a href="/landed">Landed</a>.</p>{}"#,
        if parts.is_empty() { r#"<p class="sub">No open tasks match.</p>"# } else { &parts },
        same_cli(&["fab task list --all-projects", "fab task show ID"])
    )
}
