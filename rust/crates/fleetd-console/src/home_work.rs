//! The Home and Work pages (gen3 fleetd/console_pages.py home_read 2893 and home_draw 3191, work_read 2066 over _tasks 1958).
//!
//! Neither page has a file of its own to read: gen3 reads the task list through the task handler, and Home reads what the
//! other pages read. Work reads duty 8's task record through the reader the front binds ([TaskRows], Console::with_tasks);
//! Home reads the release this front runs, the owner's queues, the rooms, the seat roster and the task record, each through
//! the reader its own page uses. A reader that is not bound, or does not read, is said on its tile, never an empty fleet.
//! Home is held behind the page under `console.refresh_s` except the tiles it reads on every draw (`fresh_tiles`).

use crate::backing::{read_json_document, BackingStore, PageData, ReadError, SourceReport};
use crate::chat::ChatPage;
use crate::decisions::DecisionStore;
use crate::live::LiveSources;
use crate::render::{ago_words, esc};
use crate::settings::ConsoleSettings;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Duty 8's open task rows (gen3 "fab task list --json --all-projects"), or why they did not read.
pub type TaskRows = Arc<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;

/// gen3 _tasks: "no task ledger is bound to this fleetd".
pub const TASKS_NOT_BOUND: &str = "no task ledger is bound to this console";
/// gen3 WORK_KEYS, the fields a board draws (no comments), and a lineage row's own verdict and successor where it carries
/// them (gen3 reads those from docs/retired-ledgers, which a gen5 release does not carry).
const WORK_KEYS: &[&str] = &["id", "title", "owner", "priority", "ts", "labels", "continued_as", "verdict", "successor"];
/// gen3 SEATS_DOWN_SHOWN / SEATS_RESTING / SEATS_NOT_READ / SEATS_PROVEN_DOWN.
const SEATS_DOWN_SHOWN: &[&str] = &["Cut off", "Crashed", "Gone", "Paused", "Unattended"];
const SEATS_PROVEN_DOWN: &[&str] = &["Cut off", "Crashed"];
const SEATS_RESTING: &[&str] = &["Paused"];
const SEATS_NOT_READ: &[&str] = &["Unknown"];
const SEATS_UP: &[&str] = &["Working", "Listening"];

fn now_s() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn str_of<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

/// One task row as the Work board draws it (gen3 _tasks): its project (the record's project, else what it is about), its
/// state as status, and its last move as last_updated.
fn work_row(row: &Value) -> Value {
    let mut out = Map::new();
    for key in WORK_KEYS {
        if let Some(v) = row.get(*key).filter(|v| !v.is_null()) {
            out.insert((*key).to_owned(), v.clone());
        }
    }
    let project = [str_of(row, "project"), str_of(row, "about")].into_iter().find(|p| !p.is_empty()).unwrap_or("");
    out.insert("project".into(), json!(project));
    let state = [str_of(row, "status"), str_of(row, "state")].into_iter().find(|s| !s.is_empty()).unwrap_or("");
    out.insert("state".into(), json!(state));
    out.insert("status".into(), json!(state));
    if let Some(stage) = row.get("stage").filter(|s| !s.is_null()) {
        out.insert("stage".into(), stage.clone());
    }
    let moved = row.get("last_updated").or_else(|| row.get("touched")).or_else(|| row.get("at")).cloned().unwrap_or(Value::Null);
    out.insert("last_updated".into(), moved);
    Value::Object(out)
}

/// The ledger a row is filed on: the project it names, else fleet - the default project, which a fresh task store
/// files under before any project is registered (a demo install's tasks name none, and were counted as lineage).
fn ledger_of(row: &Value) -> String {
    let project = str_of(row, "project");
    if project.is_empty() { "fleet".to_owned() } else { project.to_owned() }
}

/// gen3 _current_ledger: a native fleet row, task/<n> on the fleet project.
fn current_ledger(row: &Value) -> bool {
    str_of(row, "id").starts_with("task/") && ledger_of(row) == "fleet"
}

/// Whether the install keeps no fleet ledger at all: its tasks are filed under its own projects, so there is no older
/// ledger to set apart and every row is current. The Work page reads its rows the same way.
pub(crate) fn own_projects_only(rows: &[Value]) -> bool {
    !rows.iter().any(current_ledger)
}

/// gen3 _gate_open: the open rows of console.ledger_projects, a read-only ledger counting only rows not continued. The
/// retired-ledger verdict book is not in a gen5 release, so it reads as gen3's empty book (no docs/retired-ledgers).
pub(crate) fn gate_open(rows: &[Value], settings: &ConsoleSettings) -> u64 {
    if own_projects_only(rows) && !rows.iter().any(|r| settings.ledger_projects.iter().any(|p| ledger_of(r) == p.as_str())) {
        return rows.len() as u64;
    }
    let mut total = 0;
    for project in &settings.ledger_projects {
        let open = rows.iter().filter(|r| ledger_of(r) == project.as_str());
        total += if settings.readonly_ledgers.contains(project) {
            open.filter(|r| r.get("continued_as").is_none_or(Value::is_null)).count() as u64
        } else {
            open.count() as u64
        };
    }
    total
}

/// The task rows, read once: Ok(rows as the board draws them) or Err(why).
pub(crate) fn task_rows(tasks: Option<&TaskRows>) -> Result<Vec<Value>, String> {
    let read = tasks.ok_or_else(|| TASKS_NOT_BOUND.to_owned())?;
    Ok(read()?.iter().map(work_row).collect())
}

fn task_report(ok: bool, why: Option<&str>) -> SourceReport {
    let path = Path::new("<duty 8 task record>");
    if ok { SourceReport::ready("task record", path, true, 0) } else { SourceReport::unknown("task record", path, true, why.unwrap_or("")) }
}

/// The Work page (gen3 work_read): the open rows, the gate number and when they were read.
pub(crate) fn read_work(tasks: Option<&TaskRows>, settings: &ConsoleSettings) -> PageData {
    match task_rows(tasks) {
        Ok(rows) => {
            let mut doc = Map::new();
            doc.insert("state".into(), json!("ok"));
            doc.insert("gate".into(), json!(gate_open(&rows, settings)));
            doc.insert("gate_why".into(), Value::Null);
            doc.insert("notes".into(), json!([]));
            doc.insert("read_at".into(), json!(now_s()));
            doc.insert("tasks".into(), Value::Array(rows));
            let mut facts = Map::new();
            facts.insert("document".into(), Value::Object(doc));
            PageData::ready(vec![task_report(true, None)], facts)
        }
        Err(why) => PageData::unknown(task_report(false, Some(&why))),
    }
}

/// The release this front runs: <release>/bin/fleetd names <release>, whose artifact-manifest.json (when the release
/// carries one) says its commit; else the release directory's own name is the commit it was minted from.
fn release_fact() -> Value {
    let Some(root) = std::env::current_exe().ok().and_then(|exe| exe.parent()?.parent().map(PathBuf::from)) else {
        return json!({"state": "unknown", "why": "this process's executable path did not read"});
    };
    let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
    let manifest = fleetd_infra::fs::read_no_follow(&root.join("artifact-manifest.json"), 1 << 20, false).ok().and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok());
    let commit = manifest.as_ref().and_then(|m| m.get("commit")).and_then(Value::as_str).map(str::to_owned).unwrap_or(name);
    json!({"state": "ok", "commit": commit, "path": root.display().to_string()})
}

fn seat_bucket(state: &str) -> Option<&'static str> {
    if SEATS_UP.contains(&state) { Some("working") }
    else if SEATS_RESTING.contains(&state) { Some("resting") }
    else if SEATS_DOWN_SHOWN.contains(&state) { Some("down") }
    else if SEATS_NOT_READ.contains(&state) { Some("not_read") }
    else { None }
}

fn seats_fact(seats: &PageData) -> (Value, Value, Value) {
    let Some(rows) = seats.facts.get("records").and_then(Value::as_array).filter(|_| seats.state == "ok") else {
        let why = seats.sources.first().and_then(|s| s.why.clone()).unwrap_or_else(|| "the seat roster did not read".into());
        return (json!({"state": "unknown", "why": why}), Value::Null, Value::Null);
    };
    let mut counts = Map::new();
    for key in ["working", "down", "resting", "not_read"] { counts.insert(key.into(), json!(0)); }
    for row in rows {
        if let Some(b) = seat_bucket(str_of(row, "state")) {
            let n = counts[b].as_u64().unwrap_or(0) + 1;
            counts.insert(b.into(), json!(n));
        }
    }
    counts.insert("state".into(), json!("ok"));
    counts.insert("total".into(), json!(rows.iter().filter(|r| str_of(r, "state") != "Retired").count()));
    let pick = |r: &Value| json!({"seat": str_of(r, "seat"), "state": str_of(r, "state"), "reason": str_of(r, "reason")});
    let down: Vec<Value> = rows.iter().filter(|r| SEATS_DOWN_SHOWN.contains(&str_of(r, "state"))).map(pick).collect();
    let not_read: Vec<Value> = rows.iter().filter(|r| SEATS_NOT_READ.contains(&str_of(r, "state"))).map(pick).collect();
    (Value::Object(counts), Value::Array(down), Value::Array(not_read))
}

/// gen3 home_read's mood: the rollup over the roster's seats (roster.rs `mood_rollup`), its count per level, stale and no reading.
fn mood_fact(seats: &PageData, store: &BackingStore) -> Value {
    let Some(rows) = seats.facts.get("records").and_then(Value::as_array).filter(|_| seats.state == "ok") else {
        return unknown_fact("the seat roster could not be read; each seat's face and dots on the Agent roster");
    };
    let roll = crate::roster::mood_rollup(rows, store.root(), &store.global_dir());
    json!({"state": "ok", "counts": roll["counts"], "seats": roll["seats"].as_array().map_or(0, Vec::len), "stale": roll["stale"], "no_reading": roll["no_reading"]})
}

/// gen3 _mood_counts: the fleet's count per level in one line, happiest first ("😄 4 🙂 20 😐 2 🙁 3 😣 0").
fn mood_counts(counts: &Value) -> String {
    fleetd_seats::mood::LEVELS.iter().map(|(lvl, _, face)| format!("{face} {}", n(&counts[lvl.to_string()]))).collect::<Vec<_>>().join(" ")
}

fn on_you_fact(decisions: Option<&DecisionStore>, settings: &ConsoleSettings) -> Value {
    let Some(store) = decisions else { return json!({"state": "unknown", "why": "the owner's queues are not bound to this console"}) };
    let data = store.read_on_you(settings);
    let open = data.facts.get("decisions").and_then(|d| d.get("counts")).and_then(|c| c.get("open")).and_then(Value::as_u64);
    let asks = data.facts.get("asks").and_then(Value::as_array).map(Vec::len);
    match (open, asks) {
        (Some(d), Some(a)) => json!({"state": "ok", "decisions": d, "asks": a}),
        _ => {
            let why = [data.facts.get("decisions_why"), data.facts.get("asks_why")].into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
            json!({"state": "unknown", "why": if why.is_empty() { "the queues could not be read".to_owned() } else { why }})
        }
    }
}

fn chat_fact(chat: Option<&ChatPage>, settings: &ConsoleSettings) -> Value {
    let Some(chat) = chat else { return json!({"state": "unknown", "why": "the chat store is not bound to this console"}) };
    let (_, data) = chat.read("", &Map::new(), settings);
    let newest = data["rooms"].as_array().into_iter().flatten().find(|r| r["age_s"].is_i64())
        .map_or(Value::Null, |r| json!({"room": r["room"], "age_s": r["age_s"]}));
    json!({"state": "ok", "rooms": data["count"], "rows": data["rows_total"], "not_indexed": data["not_indexed"], "newest": newest})
}

fn unknown_fact(why: impl AsRef<str>) -> Value { json!({"state": "unknown", "why": why.as_ref()}) }

/// The fact of a source that did not read, with `absent` when it is not there at all: nothing has happened yet.
fn unread_fact(why: &str, said: String) -> Value {
    let absent = why == ReadError::NotFound.to_string() || why == crate::estate_readers::NO_MACHINES_YET;
    if absent { json!({"state": "unknown", "why": said, "absent": true}) } else { unknown_fact(said) }
}

fn page_fact(store: &BackingStore, key: &str, fold: impl FnOnce(Value) -> Value) -> Value {
    let Some(page) = crate::registry::page_by_key(key) else { return unknown_fact(format!("unknown page {key}")); };
    let mut data = store.read_page(page, "", &Map::new());
    if data.state != "ok" {
        let failed = data.sources.iter().find(|s| s.state != "ok");
        let why = failed.and_then(|s| s.why.as_deref()).unwrap_or("did not read");
        return unread_fact(why, match failed {
            Some(s) if !s.name.is_empty() => format!("{} did not read: {why}", s.name),
            _ => why.to_owned(),
        });
    }
    let removed = data.facts.remove("document");
    let doc = removed.unwrap_or(Value::Object(data.facts));
    if let Some(st) = doc.get("state").and_then(Value::as_str).filter(|&s| s != "ok") {
        return unknown_fact(doc.get("why").and_then(Value::as_str).unwrap_or(st));
    }
    fold(doc)
}

fn reboot_fact(store: &BackingStore) -> Value {
    match read_json_document(&store.global_path("reboot-plan.json"), store.limits().max_json_document_bytes) {
        Err(ReadError::NotFound) => json!({"state": "ok", "saved": false, "next": "no plan saved; seats return as they were"}),
        Err(w) => unknown_fact(w.to_string()),
        Ok((Value::Object(obj), _)) => {
            let (used, preset) = (obj.get("used_at").is_some_and(|v| !v.is_null()), obj.get("preset").and_then(Value::as_str).unwrap_or("custom"));
            let next = if used { format!("last plan ({preset}) was used; seats return as they were") } else { format!("plan {preset}, {} seats listed", obj.get("seats").and_then(Value::as_object).map_or(0, Map::len)) };
            json!({"state": "ok", "saved": !used, "next": next})
        }
        Ok(_) => unknown_fact("reboot plan is not a JSON object"),
    }
}

fn read_extra_tiles(store: &BackingStore, settings: &ConsoleSettings, live: &LiveSources, facts: &mut Map<String, Value>) {
    facts.insert("projects".into(), page_fact(store, "projects", |d| {
        let rows = d.get("rows").and_then(Value::as_array).or_else(|| d.get("projects").and_then(Value::as_array)).map_or(&[][..], Vec::as_slice);
        let live_rows: Vec<&Value> = rows.iter().filter(|r| r.get("retired").and_then(Value::as_bool) != Some(true) && str_of(r, "status") != "shelf").collect();
        json!({"state": "ok", "green": live_rows.iter().copied().filter(|r| str_of(r, "light") == "green").count(), "active": live_rows.iter().copied().filter(|r| str_of(r, "status") == "active").count(), "total": live_rows.len()})
    }));
    facts.insert("lands".into(), match crate::estate_readers::land_summary(store) {
        Ok(s) => json!({"state": "ok", "day": s.day, "repos": s.repos, "newest_age_s": s.newest.map(|(age, _)| age)}),
        Err(why) => unread_fact(&why, format!("the land ledger did not read: {why}")),
    });
    facts.insert("map".into(), page_fact(store, "map", |d| {
        let mut unread: Vec<String> = d.get("unanswered").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().or_else(|| v.get("source").and_then(Value::as_str)).map(str::to_owned)).collect();
        if unread.is_empty() { unread = d.get("sources").and_then(Value::as_array).into_iter().flatten().filter(|s| s.get("readable").and_then(Value::as_bool) == Some(false)).filter_map(|s| s.get("source").and_then(Value::as_str).map(str::to_owned)).collect(); }
        json!({"state": "ok", "regions": d.get("regions").and_then(Value::as_array).map_or(0, Vec::len), "unread": unread})
    }));
    facts.insert("supply".into(), page_fact(store, "quota", |d| {
        let pools = d.get("pools").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        let shared = pools.iter().find(|p| str_of(p, "state") != "UNKNOWN").map_or(Value::Null, |p| json!({"name": str_of(p, "name"), "left_pct": p.get("left_pct").cloned().unwrap_or(Value::Null), "says": str_of(p, "says")}));
        json!({"state": "ok", "pools": pools.len(), "spent": pools.iter().filter(|p| str_of(p, "act") == "spent").count(), "unread": pools.iter().filter(|p| str_of(p, "state") == "UNKNOWN").count(), "shared": shared})
    }));
    facts.insert("settings".into(), if let Some(data) = crate::live::read("settings", live, settings, &Map::new()) {
        if data.state == "ok" { json!({"state": "ok", "keys": data.facts.get("keys").and_then(Value::as_u64).unwrap_or(0), "not_default": data.facts.get("not_default").and_then(Value::as_u64).unwrap_or(0)}) }
        else { unknown_fact(data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("settings product did not read")) }
    } else {
        page_fact(store, "settings", |d| match (d.get("keys").and_then(Value::as_u64), d.get("not_default").and_then(Value::as_u64)) {
            (Some(k), Some(nd)) => json!({"state": "ok", "keys": k, "not_default": nd}),
            _ => {
                let rows = d.get("products").and_then(|p| p.get("fleet")).and_then(Value::as_array).or_else(|| d.get("rows").and_then(Value::as_array)).map_or(&[][..], Vec::as_slice);
                json!({"state": "ok", "keys": rows.len(), "not_default": rows.iter().filter(|r| !matches!(str_of(r, "source"), "" | "default")).count()})
            }
        })
    });
    facts.insert("nodes".into(), page_fact(store, "nodes", |d| {
        let rows = d.get("nodes").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        let up: Vec<&Value> = rows.iter().filter(|r| str_of(r, "state") == "UP").collect();
        let free: f64 = up.iter().filter_map(|r| r.get("free").and_then(|f| f.get("cores")).and_then(Value::as_f64)).sum();
        json!({"state": "ok", "up": up.len(), "total": rows.len(), "free_cores": free, "queued": d.get("queued").and_then(Value::as_array).map_or(0, Vec::len)})
    }));
}

/// Home (gen3 home_read): one fact per tile, each read through its own page's reader.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_home(
    store: &BackingStore, settings: &ConsoleSettings, chat: Option<&ChatPage>, decisions: Option<&DecisionStore>,
    seat_walk: Option<&dyn crate::seat_walk::SeatWalk>, tasks: Option<&TaskRows>, live: &LiveSources,
) -> PageData {
    let mut facts = Map::new();
    facts.insert("release".into(), release_fact());
    fresh_tiles(store, settings, chat, decisions, &mut facts);
    let seat_data = store.read_seats_stated(seat_walk);
    let (seats, down, not_read) = seats_fact(&seat_data);
    facts.insert("seats".into(), seats);
    facts.insert("mood".into(), mood_fact(&seat_data, store));
    facts.insert("down".into(), down);
    facts.insert("not_read".into(), not_read);
    let work = match task_rows(tasks) {
        Ok(rows) => {
            let own = own_projects_only(&rows);
            let current = rows.iter().filter(|r| (own || current_ledger(r)) && str_of(r, "priority") != "P3").count();
            json!({"state": "ok", "gate": gate_open(&rows, settings), "current": current})
        }
        Err(why) => json!({"state": "unknown", "why": why}),
    };
    facts.insert("work".into(), work);
    read_extra_tiles(store, settings, live, &mut facts);
    facts.insert("not_read_here".into(), json!([]));
    facts.insert("pages".into(), crate::registry::pages_json());
    facts.insert("page_groups".into(), crate::registry::page_groups_json());
    facts.insert("experimental_pages".into(), crate::registry::experimental_pages_json());
    if let Some(Value::Object(obj)) = fleetd_infra::fs::read_no_follow(&store.run_path("artifact-manifest.json"), 1 << 20, false).ok().and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok()) {
        if let Some(notes @ Value::Array(_)) = obj.get("notes") { facts.insert("notes".into(), notes.clone()); }
        if let (Some(art), Some(rel)) = (obj.get("artifact").and_then(Value::as_str).filter(|s| !s.is_empty()), facts.get_mut("release").and_then(Value::as_object_mut)) { rel.insert("artifact".into(), json!(art)); }
    }
    facts.insert("read_at".into(), json!(now_s()));
    PageData::ready(home_reports(&facts), facts)
}

/// Home's tiles read on every draw, its held answer or not: the owner's queues, the room census and the next-reboot plan.
/// Each is a small read whose change he acts on at once (a decision answered, a room posted to, a plan saved, a ledger that
/// stopped parsing). The rest of Home (seats, work, projects, lands, map, supply, mood, settings, nodes) is held behind the
/// page under `console.refresh_s` and refilled off the request (settings.rs page_ttl_s), as gen3 home_read holds each heavy
/// tile through console.cached (task/12672, lane home-page-p95): one draw re-reading every page's source was 110-600 ms a
/// draw on the gen5 staging hold and 170-230 ms on the live hub, the one console page at the 250 ms bar.
fn fresh_tiles(store: &BackingStore, settings: &ConsoleSettings, chat: Option<&ChatPage>, decisions: Option<&DecisionStore>, facts: &mut Map<String, Value>) {
    facts.insert("on_you".into(), on_you_fact(decisions, settings));
    facts.insert("chat".into(), chat_fact(chat, settings));
    facts.insert("reboot".into(), reboot_fact(store));
}

/// A held Home brought up to this draw: its fresh tiles read again and its sources said over what it now carries.
pub(crate) fn refresh_held_home(
    held: PageData, store: &BackingStore, settings: &ConsoleSettings, chat: Option<&ChatPage>, decisions: Option<&DecisionStore>,
) -> PageData {
    let mut facts = held.facts;
    fresh_tiles(store, settings, chat, decisions, &mut facts);
    PageData::ready(home_reports(&facts), facts)
}

fn home_reports(facts: &Map<String, Value>) -> Vec<SourceReport> {
    ["release", "on_you", "chat", "seats", "work", "projects", "lands", "map", "reboot", "supply", "mood", "settings", "nodes"].iter().map(|k| {
        let fact = facts.get(*k).unwrap_or(&Value::Null);
        if fact["state"] == "ok" { SourceReport::ready(k, Path::new("<bound reader>"), true, 0) }
        else { SourceReport::unknown(k, Path::new("<bound reader>"), true, fact["why"].as_str().unwrap_or("")) }
    }).collect()
}

fn tile(href: &str, label: &str, big: &str, sub: &str, warn: bool) -> String {
    format!(r#"<a class="tile{}" href="{}" data-home-key="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">{}</span></a>"#,
        if warn { " warn" } else { "" }, esc(href), esc(label), esc(label), esc(big), esc(sub))
}

fn unread_tile(href: &str, label: &str, fact: &Value) -> String {
    // A question mark leaves a newcomer asking what it stands for: the tile says it was not read, and its sub line
    // says why, or that the source gave no reason.
    tile(href, label, "not read", fact["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("its source did not read"), true)
}

/// A tile whose source a new install does not have yet: `words` say so, and only a source that is there and does not read is
/// drawn as one that was not read.
fn later_tile(href: &str, label: &str, fact: &Value, words: &str, draw: impl FnOnce(&Value) -> (String, String, bool)) -> String {
    if fact["absent"] == true { tile(href, label, "none yet", words, false) } else { opt_tile(href, label, fact, draw) }
}

fn opt_tile(href: &str, label: &str, fact: &Value, draw: impl FnOnce(&Value) -> (String, String, bool)) -> String {
    if fact["state"] == "ok" { let (big, sub, warn) = draw(fact); tile(href, label, &big, &sub, warn) } else { unread_tile(href, label, fact) }
}

fn n(v: &Value) -> u64 { v.as_u64().unwrap_or(0) }

/// gen3 home_draw: the tiles, then the cards under them (seats down, seats not read), then the tiles not read here yet.
pub(crate) fn draw_home(data: &PageData, door: Option<&str>) -> String {
    let f = &data.facts;
    let mut tiles = String::new();
    tiles.push_str(&opt_tile("/on-you", "On you", &f["on_you"], |o| { let (d, a) = (n(&o["decisions"]), n(&o["asks"])); let pl = |n: u64| if n == 1 { "" } else { "s" }; ((d + a).to_string(), format!("{d} decision{}, {a} ask{} waiting on you", pl(d), pl(a)), d + a > 0) }));
    tiles.push_str(&opt_tile("/work", "Work", &f["work"], |w| (n(&w["gate"]).to_string(), format!("{} on the current fleet ledger", n(&w["current"])), false)));
    let chat = &f["chat"];
    tiles.push_str(&if chat["state"] == "ok" {
        let newest = chat["newest"].as_object().map_or_else(|| "no rows".to_owned(), |r| {
            format!("newest {}, {} ago", r.get("room").and_then(Value::as_str).unwrap_or(""), ago_words(r.get("age_s").and_then(Value::as_u64).unwrap_or(0)))
        });
        let mut t = tile("/chat", "Chat", &n(&chat["rooms"]).to_string(), &format!("rooms, {} rows, {newest}", n(&chat["rows"])), false);
        if n(&chat["not_indexed"]) > 0 {
            t.push_str(&tile("/health", "Rooms not indexed", &n(&chat["not_indexed"]).to_string(), "the index is still catching up", true));
        }
        t
    } else { unread_tile("/chat", "Chat", chat) });
    let seats = &f["seats"];
    tiles.push_str(&if seats["state"] == "ok" {
        let (down, resting, not_read) = (n(&seats["down"]), n(&seats["resting"]), n(&seats["not_read"]));
        tile("/seats", "Seats at work", &format!("{} of {}", n(&seats["working"]), n(&seats["total"])),
            &format!("working or listening, of the seats not retired; {down} down, {resting} resting, {not_read} not read"), down + resting + not_read > 0)
    } else { unread_tile("/seats", "Seats", seats) });
    tiles.push_str(&opt_tile("/health", "This fleetd", &f["release"], |r| {
        let art = str_of(r, "artifact");
        (str_of(r, "commit").chars().take(12).collect(), if art.is_empty() { "the release this front runs".to_owned() } else { format!("{art} — the release this front runs") }, false)
    }));
    tiles.push_str(&opt_tile("/projects", "Projects", &f["projects"], |p| (format!("{} green", n(&p["green"])), format!("{} active of {} worked on", n(&p["active"]), n(&p["total"])), false)));
    tiles.push_str(&later_tile("/landed", "Lane speed", &f["lands"], "no change has landed here yet", |l| {
        let newest = l["newest_age_s"].as_u64().map_or_else(|| "none".to_owned(), |a| format!("{} ago", ago_words(a)));
        (format!("{} lands in 24 h", n(&l["day"])), format!("over {} repos' land ledgers; newest {newest}", n(&l["repos"])), false)
    }));
    tiles.push_str(&later_tile("/map", "Map", &f["map"], "no map has been made here yet", |m| {
        let unread: Vec<&str> = m["unread"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let tail = if unread.is_empty() { "no source unread".to_owned() } else { format!("not read: {}", unread.join(", ")) };
        (n(&m["regions"]).to_string(), format!("regions to search; {tail}"), !unread.is_empty())
    }));
    tiles.push_str(&opt_tile("/health", "Next reboot", &f["reboot"], |r| (if r["saved"].as_bool() == Some(true) { "planned" } else { "as it was" }.to_owned(), r["next"].as_str().unwrap_or("").to_owned(), false)));
    tiles.push_str(&opt_tile("/quota", "Supply", &f["supply"], |s| {
        let sh = s["shared"].as_object();
        let big = sh.and_then(|o| o.get("left_pct")).and_then(Value::as_f64).map_or_else(|| "not read".to_owned(), |v| format!("{v:.0}% left"));
        let name = sh.and_then(|o| o.get("name")).and_then(Value::as_str).filter(|x| !x.is_empty()).unwrap_or("no pool read");
        let says = sh.and_then(|o| o.get("says")).and_then(Value::as_str).filter(|x| !x.is_empty()).map_or_else(String::new, |x| format!(": {x}"));
        let (pools, spent, unread) = (n(&s["pools"]), n(&s["spent"]), n(&s["unread"]));
        (big, format!("{name}{says}; {pools} pool{}, {spent} spent, {unread} not read", if pools == 1 { "" } else { "s" }), spent > 0 || sh.is_none())
    }));
    tiles.push_str(&opt_tile("/roster", "Fleet mood", &f["mood"], |m| {
        let low = n(&m["counts"]["1"]) + n(&m["counts"]["2"]);
        (mood_counts(&m["counts"]), format!("of the roster's {} seats: {} stale, {} no reading; each seat's face and its capability dots on the Agent roster", n(&m["seats"]), n(&m["stale"]), n(&m["no_reading"])), low > 0)
    }));
    tiles.push_str(&opt_tile("/settings", "Settings", &f["settings"], |s| (n(&s["not_default"]).to_string(), format!("of fleet's {} keys not at their default; fab's are on Settings too", n(&s["keys"])), false)));
    tiles.push_str(&later_tile("/nodes", "Nodes", &f["nodes"], "no machine has reported yet", |nd| { let (up, tot) = (n(&nd["up"]), n(&nd["total"])); (format!("{up} of {tot}"), format!("{:.0} cores free, {} queued", nd["free_cores"].as_f64().unwrap_or(0.0), n(&nd["queued"])), up < tot) }));

    let mut cards = String::new();
    if let Some(down) = f.get("down").and_then(Value::as_array) {
        if !down.is_empty() {
            let resting = down.iter().filter(|r| SEATS_RESTING.contains(&str_of(r, "state"))).count();
            let each: String = down.iter().map(|r| {
                let (seat, state) = (str_of(r, "seat"), str_of(r, "state"));
                let tone = if SEATS_PROVEN_DOWN.contains(&state) { "bad" } else if state != "Paused" { "warn" } else { "" };
                let act = door.filter(|_| !seat.is_empty()).map_or_else(String::new, |d| {
                    let label = match state { "Unattended" => "Restart its coordinator", "Paused" => "End its rest, then resume", _ => "Resume or relaunch" };
                    let href = format!("{d}?seat={}", crate::pages_b2::qenc(seat));
                    format!(r#"<a class="button" href="{}">{label}</a> <a class="button" href="{}">Archive</a>"#, esc(&href), esc(&format!("{href}&action=archive")))
                });
                format!(r#"<div class="node"><h3>{} <span class="pill {tone}">{}</span></h3><p class="sub">{}</p>{act}</div>"#,
                    esc(seat), esc(state), esc(&str_of(r, "reason").chars().take(240).collect::<String>()))
            }).collect();
            let rest = if resting > 0 { format!("; {resting} resting beside them") } else { String::new() };
            cards.push_str(&format!(r#"<h2>Seats down <small>{} crashed, cut off or gone{rest}; each opens your door on it</small></h2><div class="nodes">{each}</div>"#, down.len() - resting));
            if door.is_none() {
                cards.push_str(r#"<p class="notice warn">Your door is not running in this fleetd, so nothing here can bring a seat back.</p>"#);
            }
        }
    }
    if let Some(unknown) = f.get("not_read").and_then(Value::as_array).filter(|u| !u.is_empty()) {
        let items: String = unknown.iter().map(|r| format!(r#"<li><b>{}</b> <span class="sub">{}</span></li>"#,
            esc(str_of(r, "seat")), esc(&str_of(r, "reason").chars().take(240).collect::<String>()))).collect();
        cards.push_str(&format!(r#"<details><summary>{} seat{} not read <small>their state could not be told, so they are not listed as down; <a href="/seats?state=Unknown">on Seats</a></small></summary><ul>{items}</ul></details>"#,
            unknown.len(), if unknown.len() == 1 { "" } else { "s" }));
    }
    let map_form = r#"<form class="find" method="get" action="/map"><input name="q" placeholder="Search map" aria-label="Search map"><button type="submit" class="pill">Search</button></form>"#;
    let notes_list = f.get("notes").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let notes_html = if notes_list.is_empty() {
        String::new()
    } else {
        let items: String = notes_list.iter().filter_map(Value::as_str).map(|s| format!("<li>{}</li>", esc(s))).collect();
        format!(r#"<details><summary>Fleet notes ({})</summary><ul>{items}</ul></details>"#, notes_list.len())
    };
    format!(r#"<h1>Home <small>the fleet console: real numbers, or it says what it could not read</small></h1>{map_form}<div class="home-grid-tools" data-home-tools hidden><button type="button" data-customize aria-pressed="false" aria-controls="home-tiles">Customize tiles</button><details><summary>Hidden tiles (<span data-hidden-count>0</span>)</summary><div data-hidden-tiles></div></details><button type="button" data-reset-tiles>Reset layout</button><span role="status" aria-live="polite">Drag a Move handle, or use its arrow keys. Saved in this browser only.</span></div><div class="tiles" id="home-tiles" data-home-grid>{tiles}</div>{notes_html}{cards}"#)
}

#[cfg(test)]
mod ledger_tests {
    use super::*;

    fn rows(projects: &[(&str, &str)]) -> Vec<Value> {
        projects.iter().map(|(id, project)| json!({"id": id, "project": project})).collect()
    }

    /// An install whose tasks are all filed under its own projects has no older ledger: every open row counts. One fleet
    /// row, or one on a ledger the settings name, and another project's rows stand apart again.
    #[test]
    fn an_install_with_only_its_own_projects_counts_every_open_task() {
        let settings = ConsoleSettings::default();
        assert_eq!(gate_open(&rows(&[("task/1", "demo"), ("task/2", "shop")]), &settings), 2);
        assert_eq!(gate_open(&rows(&[("task/1", "demo"), ("task/2", "fleet")]), &settings), 1);
        let with_fabric = ConsoleSettings {
            ledger_projects: vec!["fleet".into(), "fabric".into()],
            ..ConsoleSettings::default()
        };
        assert_eq!(gate_open(&rows(&[("task/1", "demo"), ("fabric/2", "fabric")]), &with_fabric), 1);
        assert_eq!(gate_open(&[], &settings), 0);
    }
}
