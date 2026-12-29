//! The Map page (`/map`) and Home's Map tile: width before depth, find what exists, then follow its address (big ask 12).
//!
//! The boxes region (the producer's v1 `box-map.json` record, read by `map_index/boxmap.rs`) is drawn as one card per box: its
//! state (UNKNOWN drawn apart from every read state), each CPU and card booking with holder and until, serving endpoints
//! with health, and now against projected per purpose. Only fields the record carries are drawn. A failed upstream source
//! or a map older than `map.box_map.stale_after_s` shows a banner with the map's age; a box map that did not read shows
//! UNKNOWN with its reason, and the last box map this console read (with its age) when it holds one, never empty houses.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use fleetd_store::map_index::{self, MapIndex};
use serde_json::{json, Map, Value};

use crate::backing::{PageData, SourceReport};
use crate::pages_b2::{now_epoch as now_s, qenc, sv as s};
use crate::render::{ago_words, esc};

/// Where the page's source report says it read from: the front's resident index, not a file.
const SOURCE_PATH: &str = "<in-process map index>";
pub(crate) const NOT_BOUND: &str = "the map index is not bound to this console";
const MAX_QUERY: usize = 200;
const ROWS_SHOWN: usize = 100;

/// The front's map index behind the page, with the regions read held `console.map_ttl_s` (shared by Home and the page)
/// and the last box map that read, kept so a failed read never draws an empty land.
pub(crate) struct MapReader {
    index: Arc<MapIndex>,
    ttl_s: f64,
    search_s: f64,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    regions: Option<(Instant, Value)>,
    /// (unix seconds read, the boxes source record, its region rows) of the last read whose boxes source was readable.
    boxes: Option<(f64, Value, Vec<Value>)>,
}

impl std::fmt::Debug for MapReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MapReader(..)")
    }
}

impl MapReader {
    pub(crate) fn new(index: Arc<MapIndex>, ttl_s: f64, search_s: f64) -> Self {
        Self { index, ttl_s, search_s, held: Mutex::new(Held::default()) }
    }

    /// `MapIndex::regions` as `fleet map --regions --json` prints it, held `ttl_s`; when its boxes source did not read and
    /// an earlier read's did, that read rides along as `last_good_boxes` with its age.
    fn regions(&self) -> Value {
        if let Some((at, doc)) = &self.held.lock().unwrap_or_else(PoisonError::into_inner).regions {
            if at.elapsed().as_secs_f64() < self.ttl_s {
                return doc.clone();
            }
        }
        let mut doc = self.index.regions(None).to_json();
        let now = now_s();
        let boxes = doc["sources"].as_array().and_then(|s| s.iter().find(|r| r["source"] == "boxes")).cloned();
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        match boxes {
            Some(src) if src["readable"] == true => {
                let rows = doc["regions"].as_array().into_iter().flatten().filter(|r| r["source"] == "boxes").cloned().collect();
                held.boxes = Some((now, src, rows));
            }
            Some(_) => {
                if let (Some((at, src, rows)), Some(m)) = (&held.boxes, doc.as_object_mut()) {
                    m.insert("last_good_boxes".into(), json!({"read_at": at, "age_s": now - at, "source": src, "rows": rows}));
                }
            }
            None => {}
        }
        held.regions = Some((Instant::now(), doc.clone()));
        doc
    }

    /// `MapIndex::query` as `fleet map WORDS --json` prints it, inside `console.map_search_s`, each source with the
    /// header line the verb prints for it.
    fn search(&self, q: &str) -> Value {
        let res = self.index.query(q, None, None, None, Some(self.search_s), None);
        let mut doc = res.to_json();
        if let Some(rows) = doc["sources"].as_array_mut() {
            for (row, rec) in rows.iter_mut().zip(&res.sources) {
                row["header"] = Value::String(map_index::header(rec));
            }
        }
        doc
    }
}

fn query_words(query: &Map<String, Value>) -> String {
    let q = query.get("q").and_then(Value::as_str).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    q.chars().take(MAX_QUERY).collect()
}

/// The page cache key's query part: the folded search, so each search is held apart and a browse is one entry.
pub(crate) fn cache_key(query: &Map<String, Value>) -> String {
    let q = query_words(query);
    if q.is_empty() { "map".to_owned() } else { format!("map:q={q}") }
}

/// The page's data: the regions, and the search when `?q=` asks one. A console with no index bound says so.
pub(crate) fn read(reader: Option<&MapReader>, query: &Map<String, Value>) -> PageData {
    let Some(reader) = reader else {
        return PageData::unknown(SourceReport::unknown("agent map", Path::new(SOURCE_PATH), true, NOT_BOUND));
    };
    let q = query_words(query);
    let search = if q.is_empty() {
        Value::Null
    } else if q.starts_with('-') {
        json!({"error": "a search starts with a word, not a flag"})
    } else {
        reader.search(&q)
    };
    let mut doc = reader.regions();
    if let Some(m) = doc.as_object_mut() {
        m.insert("q".into(), Value::String(q));
        m.insert("search".into(), search);
    }
    let mut facts = Map::new();
    facts.insert("document".into(), doc);
    PageData::ready(vec![SourceReport::ready("agent map", Path::new(SOURCE_PATH), true, 0)], facts)
}

/// A number as a person reads it: whole numbers bare, others to one place.
fn num(v: &Value) -> Option<String> {
    let f = v.as_f64()?;
    Some(if f.fract() == 0.0 { format!("{f:.0}") } else { format!("{f:.1}") })
}

/// ago_words draws a negative age (a clock stepped back) as `0s`.
fn ago(secs: f64) -> String {
    ago_words(secs.round() as i64)
}

fn pill(cls: &str, t: &str) -> String {
    format!(r#"<span class="pill {cls}">{}</span>"#, esc(t))
}

fn home_href(row: &Value) -> String {
    let (kind, name, address) = (s(row, "kind"), s(row, "name"), s(row, "address"));
    match kind {
        "project" => format!("/projects?q={}", qenc(name)),
        "lanes" => format!("/lanes?project={}", qenc(name)),
        // A visitor's row carries no name, only its address.
        "room" => format!("/chat/{}", qenc(if name.is_empty() { address.trim_start_matches("room:") } else { name })),
        "chat" if address.starts_with("room:") => {
            let room = address["room:".len()..].rsplit_once(':').map_or(&address["room:".len()..], |(r, _)| r);
            format!("/chat/{}", qenc(room))
        }
        "task" => format!("/work?q={}", qenc(address)),
        "cv" if address.starts_with("cv:") => format!("/sessions?q={}", qenc(&address["cv:".len()..])),
        "box" => format!("/map#box-{}", qenc(name)),
        _ => format!("/map?q={}", qenc(if name.is_empty() { address } else { name })),
    }
}

fn hit_rows<'a>(rows: impl Iterator<Item = &'a Value>) -> String {
    let body: String = rows.map(|r| {
        let shown = if s(r, "address").is_empty() { s(r, "name") } else { s(r, "address") };
        format!(r#"<tr><td><a href="{}"><code>{}</code></a></td><td>{}</td><td>{}</td></tr>"#,
            esc(&home_href(r)), esc(shown), esc(if s(r, "kind") == "verb" { "command" } else { s(r, "kind") }), esc(s(r, "gist")))
    }).collect();
    format!(r#"<div class="scroll"><table class="cols"><thead><tr><th>Address</th><th>Kind</th><th>About</th></tr></thead><tbody>{body}</tbody></table></div>"#)
}

fn search_html(found: &Value) -> String {
    if found.is_null() {
        return String::new();
    }
    let mut out = String::new();
    if let Some(e) = found["error"].as_str() {
        out.push_str(&format!(r#"<p class="notice warn">{}</p>"#, esc(e)));
    }
    let sources = found["sources"].as_array().map_or(&[][..], Vec::as_slice);
    let missing = found["unanswered"].as_array().map_or(&[][..], Vec::as_slice);
    if !missing.is_empty() {
        let names: Vec<String> = missing.iter().map(|m| format!("{} {}", s(m, "source"), s(m, "state"))).collect();
        out.push_str(&format!(r#"<p class="notice warn">Partial result: {} of {} sources answered; {}. The rest follow.</p>"#,
            sources.len().saturating_sub(missing.len()), sources.len(), esc(&names.join(", "))));
    }
    for src in sources {
        let head = if s(src, "header").is_empty() { s(src, "source") } else { s(src, "header") };
        out.push_str(&format!("<h3>{}</h3>", esc(head)));
        let hits = src["hits"].as_array().map_or(&[][..], Vec::as_slice);
        if !hits.is_empty() {
            out.push_str(&hit_rows(hits.iter()));
        }
    }
    if let Some(ms) = found["elapsed_ms"].as_i64() {
        out.push_str(&format!(r#"<p class="sub">{ms} ms</p>"#));
    }
    out
}

/// The map's freshness, from the boxes source record the reader carries (`envelope_age_s`, `stale_after_s`,
/// `producer.sources`): says the map is old past `stale_after_s`, that a part did not answer when one failed, the age always.
fn freshness_html(src: &Value, age: Option<f64>) -> String {
    let stale = src["stale_after_s"].as_f64();
    let failed: Vec<String> = src["failed"].as_array().into_iter().flatten().map(|f| {
        let (name, error) = (s(f, "name"), s(&src["producer"]["sources"][s(f, "name")], "error"));
        if error.is_empty() { name.to_owned() } else { format!("{name} ({error})") }
    }).collect();
    let mut notes = Vec::new();
    match (age, stale) {
        (None, _) => notes.push("The map's time is ahead of this computer's clock, so its age is not known".to_owned()),
        (Some(a), Some(st)) if a > st => notes.push(format!("The map is old: read {} ago, and it should be no older than {}", ago(a), ago(st))),
        _ => {}
    }
    if !failed.is_empty() {
        notes.push(format!("Not all of it is new: {} did not answer; each box keeps its last good values, with their ages", failed.join("; ")));
    }
    if notes.is_empty() && src["degraded"] == true { notes.push("Something is missing on this map".to_owned()); }
    let age_line = match (age, stale) {
        (Some(a), Some(st)) => format!("map {} old, and it should be no older than {}", ago(a), ago(st)),
        (Some(a), None) => format!("map {} old", ago(a)),
        _ => "age of the map not known".to_owned(),
    };
    let banner = if notes.is_empty() { String::new() } else { format!(r#"<p class="notice warn" data-map-banner>{}</p>"#, esc(&notes.join(". "))) };
    format!(r#"{banner}<p class="sub">{}</p>"#, esc(&age_line))
}

fn row_line(name: &str, r: &Value) -> String {
    let mut what = s(r, "purpose").to_owned();
    if !s(r, "use").is_empty() {
        what.push_str(&format!(" ({})", s(r, "use")));
    }
    let mut out = format!("<li><b>{}</b> reserved{}", esc(name), if what.is_empty() { String::new() } else { format!(": {}", esc(&what)) });
    if !s(r, "holder").is_empty() {
        out.push_str(&format!(", holder {}", esc(s(r, "holder"))));
    }
    if !s(r, "until").is_empty() {
        out.push_str(&format!(", until {}", esc(s(r, "until"))));
    }
    if !s(r, "source").is_empty() {
        out.push_str(&format!(r#" <span class="sub">{}</span>"#, esc(s(r, "source"))));
    }
    out.push_str("</li>");
    out
}

/// Each CPU and card booking, holder and until where the record has them. An empty resource is "no booking" only when
/// the record read it: a name in `unknown` or a `stale` booking block is UNKNOWN, never free.
fn booking_html(b: &Value, unknown: &[&str]) -> String {
    let bk = &b["booking"];
    let Some(res) = bk["resources"].as_object() else { return String::new() };
    let stale = s(bk, "stale");
    let mut items = String::new();
    for (name, rows) in res {
        let rows = rows.as_array().map_or(&[][..], Vec::as_slice);
        if rows.is_empty() {
            let unread = !stale.is_empty() || unknown.iter().any(|u| *u == "booking" || *u == format!("booking.{name}") || u.starts_with(&format!("booking.{name}.")));
            items.push_str(&format!("<li><b>{}</b> {}</li>", esc(name), if unread { "reservation not read" } else { "nothing reserved" }));
        }
        for r in rows {
            items.push_str(&row_line(name, r));
        }
    }
    let mut out = if items.is_empty() { String::new() } else { format!(r#"<ul class="booking">{items}</ul>"#) };
    if !stale.is_empty() {
        out.push_str(&format!(r#"<p class="sub">reservations from the last good read: {}</p>"#, esc(stale)));
    }
    let notes: Vec<&str> = bk["notes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !notes.is_empty() {
        out.push_str(&format!(r#"<p class="sub">{}</p>"#, esc(&notes.join("; "))));
    }
    out
}

fn serving_html(b: &Value) -> String {
    let rows = b["serving"].as_array().map_or(&[][..], Vec::as_slice);
    if rows.is_empty() {
        return String::new();
    }
    let items: String = rows.iter().map(|r| {
        let port = num(&r["port"]).map_or_else(String::new, |p| format!(" :{p}"));
        let health = match s(r, "health") { "ok" => pill("ok", "ok"), "down" => pill("bad", "not answering"), _ => pill("warn", "UNKNOWN") };
        let extra: Vec<String> = ["purpose", "gpu", "model"].iter().filter(|k| !s(r, k).is_empty()).map(|k| format!("{k} {}", s(r, k))).collect();
        format!(r#"<li>{health} <b>{}</b>{port} <span class="sub">{}</span></li>"#, esc(s(r, "name")), esc(&extra.join(", ")))
    }).collect();
    format!(r#"<p class="sub">Running</p><ul class="serving">{items}</ul>"#)
}

fn measured(p: &Value, rate: &str) -> Vec<String> {
    let mut parts = Vec::new();
    if !s(p, "model").is_empty() {
        parts.push(s(p, "model").to_owned());
    }
    if let Some(t) = num(&p[rate]) {
        parts.push(format!("{t} tok/s"));
    }
    if !s(p, "engine").is_empty() {
        parts.push(format!("on {}", s(p, "engine")));
    }
    parts
}

/// Now against projected, per purpose, from the fields each block carries.
fn purposes_html(b: &Value) -> String {
    let (now, proj) = (b["now"]["purposes"].as_object(), b["projected"]["purposes"].as_object());
    let mut keys: Vec<&String> = now.into_iter().flatten().chain(proj.into_iter().flatten()).map(|(k, _)| k).collect();
    keys.sort();
    keys.dedup();
    let items: String = keys.into_iter().map(|k| {
        let mut said = Vec::new();
        if let Some(n) = now.and_then(|m| m.get(k)) {
            let m = measured(n, "tok_s");
            if !m.is_empty() { said.push(format!("now {}", m.join(" "))); }
        }
        if let Some(p) = proj.and_then(|m| m.get(k)) {
            let mut m = measured(p, "predicted_tok_s");
            if let Some(bar) = num(&p["bar_tok_s"]) { m.push(format!("(aim {bar})")); }
            if !s(p, "blocker").is_empty() { m.push(format!("blocked: {}", s(p, "blocker"))); }
            if !m.is_empty() { said.push(format!("projected {}", m.join(" "))); }
        }
        if said.is_empty() { String::new() } else { format!("<li><b>{}</b> {}</li>", esc(k), esc(&said.join("; "))) }
    }).collect();
    if items.is_empty() { String::new() } else { format!(r#"<p class="sub">Now and projected</p><ul class="purposes">{items}</ul>"#) }
}

/// One box as a card: UNKNOWN state is drawn apart from every read state (its own pill word and a dashed card).
fn box_card(row: &Value, map_age: Option<f64>) -> String {
    let b = &row["box"];
    let id = if s(b, "id").is_empty() { s(row, "name") } else { s(b, "id") };
    let state = s(b, "state");
    let (cls, word) = match state {
        "up" => ("ok", "up"),
        "asleep" => ("", "asleep"),
        "maint" => ("warn", crate::nodes_page::hold_kind(state)),
        "down" => ("bad", "down"),
        _ => ("bad", "UNKNOWN"),
    };
    let unknown_state = word == "UNKNOWN";
    let unknown: Vec<&str> = b["unknown"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let skewed = unknown.iter().any(|u| u.starts_with("state_age_s "));
    let mut sub = Vec::new();
    if unknown_state {
        sub.push("state not read".to_owned());
    }
    if !s(b, "state_source").is_empty() {
        sub.push(s(b, "state_source").to_owned());
    }
    match (b["state_age_s"].as_f64(), map_age) {
        (Some(a), Some(elapsed)) if !skewed => sub.push(format!("state {} old", ago(a + elapsed))),
        _ if skewed || b.get("state_age_s").is_some() => sub.push("state age UNKNOWN".to_owned()),
        _ => {}
    }
    let role = b["role"].get("role").and_then(Value::as_str).filter(|r| !r.is_empty()).map_or_else(String::new, |r| format!(r#"<p class="sub">role: {}</p>"#, esc(r)));
    // The record's own field names tell a reader nothing: they are counted, and named on hover.
    let unread = match unknown.len() {
        0 => String::new(),
        n => format!(r#"<p class="sub" title="{}">{} about this computer not read</p>"#, esc(&unknown.join(", ")), if n == 1 { "1 fact".to_owned() } else { format!("{n} facts") }),
    };
    // A card says what the box is and how much it holds; each booking, server and projection is one press away.
    let count = |v: &Value| v.as_array().map_or(0, Vec::len);
    let down = b["serving"].as_array().into_iter().flatten().filter(|r| s(r, "health") == "down").count();
    let booked: usize = b["booking"]["resources"].as_object().into_iter().flatten().map(|(_, rows)| count(rows)).sum();
    let says = format!("{booked} reserved, {} running{}", count(&b["serving"]), if down > 0 { format!(", {down} not answering") } else { String::new() });
    let holds = format!("{}{}{}{unread}", booking_html(b, &unknown), serving_html(b), purposes_html(b));
    let holds = if holds.is_empty() { holds } else { format!("<details><summary>{says}</summary>{holds}</details>") };
    // The dashed edge is this card's own style: the shell's stylesheet is every page's weight (the chat page's bar).
    format!(r#"<div class="node box{}" id="box-{}" data-state="{}"><h3>{} {}</h3><p class="sub">{}</p>{role}{holds}</div>"#,
        if unknown_state { r#" unknown" style="border:1px dashed var(--bad)"# } else { "" }, esc(id), if unknown_state { "unknown" } else { state }, esc(id), pill(cls, word),
        esc(&sub.join(" · ")))
}

/// The boxes region: its freshness, then a card per box. A box map that did not read is UNKNOWN with its reason, and the
/// last box map this console read is drawn under it with its age when it holds one; otherwise no box is drawn.
fn boxes_html(doc: &Value) -> String {
    let Some(src) = doc["sources"].as_array().and_then(|s| s.iter().find(|r| r["source"] == "boxes")) else { return String::new() };
    let mut out = r#"<h2 id="boxes">Boxes <small>the physical box map, one card per box</small></h2>"#.to_owned();
    let now = now_s();
    if src["state"] == fleetd_store::map_index::STATE_NOT_SET_UP {
        out.push_str(&format!(r#"<p class="sub" title="{}">Not set up: {NO_BOXES}.</p>"#, esc(s(src, "reason"))));
        return out;
    }
    let (src, rows): (&Value, Vec<&Value>) = if src["readable"] == true {
        (src, doc["regions"].as_array().into_iter().flatten().filter(|r| r["source"] == "boxes").collect())
    } else {
        out.push_str(&format!(r#"<p class="notice warn" data-map-banner>The box map was not read: {}</p>"#, esc(s(src, "reason"))));
        let last = &doc["last_good_boxes"];
        if !last.is_object() {
            out.push_str(r#"<p class="sub">No box is drawn: the box map did not read, which is not an empty fleet.</p>"#);
            return out;
        }
        let since = last["read_at"].as_f64().filter(|at| *at <= now).map_or_else(|| "at a time not known".to_owned(), |at| format!("{} ago", ago(now - at)));
        out.push_str(&format!(r#"<p class="notice warn">Showing the last box map this console read, {since}; nothing newer read.</p>"#));
        (&last["source"], last["rows"].as_array().into_iter().flatten().collect())
    };
    // as_of is the producer's generation time. Age at index read freezes across both cache holds and outages.
    // Never promote a clock-skewed reading to a trusted one without a fresh read.
    let age = src["envelope_age_s"].as_f64().and_then(|_| src["as_of"].as_f64()).map(|at| now - at).filter(|a| *a >= 0.0);
    out.push_str(&freshness_html(src, age));
    let cards: String = rows.into_iter().map(|row| box_card(row, age)).collect();
    out.push_str(&format!(r#"<div class="nodes">{cards}</div>"#));
    out
}

/// The box map's own reason names a setting key; the page says this and keeps the key in the title.
const NO_BOXES: &str = "no list of your computers has been given to fleet";

/// What a source's rows are called on the page: its tile's name and the noun under its count, in plain words.
fn source_words(name: &str) -> (&str, &str) {
    match name {
        "projects" => ("projects", "active projects"),
        "lanes" => ("projects with branches", "active projects with branches"),
        "rooms" => ("rooms", "rooms and meetings"),
        "store" => ("store", "stored facts"),
        "tasks" => ("tasks", "tasks"),
        "journals" => ("journals", "journal entries"),
        "docs" => ("docs", "docs"),
        "commits" => ("commits", "commits"),
        "chat" => ("chat", "chat messages"),
        "cv" => ("cv", "transcripts"),
        "verbs" => ("commands", "commands"),
        "boxes" => ("boxes", "boxes"),
        _ => (name, "entries"),
    }
}

/// The noun under a count of one.
fn one_of(noun: &str) -> String {
    match noun {
        "boxes" => "box".into(),
        "rooms and meetings" => "room or meeting".into(),
        "active projects with branches" => "active project with branches".into(),
        _ => noun.strip_suffix("ies").map_or_else(|| noun.strip_suffix('s').unwrap_or(noun).to_owned(), |head| format!("{head}y")),
    }
}

fn regions_html(doc: &Value, query: &Map<String, Value>) -> String {
    let picked = query.get("source").and_then(Value::as_str).unwrap_or("").trim();
    let sources = doc["sources"].as_array().map_or(&[][..], Vec::as_slice);
    let tiles: String = sources.iter().map(|src| {
        let name = s(src, "source");
        let unset = src["state"] == fleetd_store::map_index::STATE_NOT_SET_UP;
        let (label, noun) = source_words(name);
        let (big, sub) = if src["readable"] == true {
            let count = num(&src["count"]).unwrap_or_else(|| "0".into());
            let noun = if count == "1" { one_of(noun) } else { noun.to_owned() };
            (count, noun)
        } else if unset {
            ("not set up".to_owned(), if name == "boxes" { NO_BOXES.to_owned() } else { s(src, "reason").to_owned() })
        } else {
            ("not read".to_owned(), if s(src, "reason").is_empty() { "not read".to_owned() } else { s(src, "reason").to_owned() })
        };
        crate::pages_b1::tile(&format!("/map?source={}#list", qenc(name)), label, &big, &sub, src["readable"] != true && !unset)
    }).collect();
    let mut out = format!(r#"<h2>Sources</h2><div class="tiles">{tiles}</div>"#);
    if !picked.is_empty() {
        let rows: Vec<&Value> = doc["regions"].as_array().into_iter().flatten().filter(|r| s(r, "source") == picked).collect();
        // A list still being built or not read is not an empty one.
        if let Some(src) = sources.iter().find(|r| s(r, "source") == picked && r["readable"] != true) {
            let why = Some(s(src, "reason")).filter(|w| !w.is_empty()).unwrap_or("not read");
            return out + &format!(r#"<h3 id="list">{}</h3><p class="notice warn">Not read just now: {}.</p>"#, esc(source_words(picked).0), esc(why));
        }
        out.push_str(&format!("<h3 id=\"list\">{} <small>{}</small></h3>", esc(source_words(picked).0), rows.len()));
        // A visitor's rows can come without name and address: say so once, not as empty lines.
        let total = rows.len();
        let rows: Vec<&Value> = rows.into_iter().filter(|r| !s(r, "address").is_empty() || !s(r, "name").is_empty()).collect();
        if rows.len() < total {
            out.push_str(&format!(r#"<p class="sub">Sign in to read the names of {}.</p>"#, if rows.is_empty() { "these".to_owned() } else { format!("{} more", total - rows.len()) }));
        }
        let (shown, nav) = crate::pages_b2::row_window(&rows, query, "map_page", "/map", ROWS_SHOWN);
        let nav = nav.replace("\">Previous", "#list\">Previous").replace("\">Next", "#list\">Next");
        if !shown.is_empty() { out.push_str(&hit_rows(shown.iter().copied())); }
        out.push_str(&nav);
    }
    out
}

pub(crate) fn draw(data: &PageData, query: &Map<String, Value>) -> String {
    let head = "<h1>Map</h1>";
    if data.state != "ok" {
        let why = data.sources.first().and_then(|r| r.why.as_deref()).unwrap_or("source unreadable");
        return format!(r#"{head}<p class="notice warn">UNKNOWN: {}</p>"#, esc(why));
    }
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let form = format!(r#"<form class="find" method="get" action="/map"><input name="q" value="{}" aria-label="Search the map" placeholder="Search tasks, docs and chat"><button type="submit" class="pill">Search</button></form>"#, esc(s(doc, "q")));
    format!("{head}{form}{}{}{}", search_html(&doc["search"]), boxes_html(doc), regions_html(doc, query))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_and_last_good_maps_go_stale_without_another_successful_read() {
        // The index read this map one second after generation. It has since spent hours in the console.
        let src = json!({"source": "boxes", "readable": true, "as_of": 1_700_000_000.0,
                         "envelope_age_s": 1.0, "stale_after_s": 60.0});
        let rows = json!([{"source": "boxes", "box": {"id": "worker", "state": "up", "state_age_s": 2}}]);
        let held = json!({"sources": [src], "regions": rows});
        let fallback = json!({"sources": [{"source": "boxes", "readable": false, "reason": "offline"}],
                              "last_good_boxes": {"read_at": 1_700_000_001.0, "age_s": 0.0, "source": src, "rows": rows}});
        let render = |doc| {
            let data = PageData { state: "ok".into(), sources: vec![], facts: Map::from_iter([("document".into(), doc)]) };
            draw(&data, &Map::new())
        };
        for html in [render(held), render(fallback)] {
            assert!(html.contains("data-map-banner>The map is old: read "), "age froze at the successful read: {html}");
            assert!(html.contains("id=\"box-worker\"") && !html.contains("state 2s old") && !html.contains("read, 0s ago"));
        }
        let mut skewed = src;
        skewed["envelope_age_s"] = Value::Null;
        assert!(render(json!({"sources": [skewed]})).contains("age of the map not known"));
    }
}
