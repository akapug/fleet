
use crate::backing::{read_json_document, BackingStore, PageData, ReadError, SourceReport};
use crate::chat::ChatPage;
use crate::decisions::DecisionStore;
use crate::live::LiveSources;
use crate::look_home::Going;
use crate::render::{ago_words, esc};
use crate::roster::epoch_secs;
use crate::settings::ConsoleSettings;
use fleetd_infra::plural::plural;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub type TaskRows = Arc<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;

/// The rows of that record with these ids, open or ended: what landed is named by tasks that have mostly ended.
pub type TasksById = Arc<dyn Fn(&[String]) -> Result<Vec<Value>, String> + Send + Sync>;

pub type TaskHealth = Arc<dyn Fn() -> Result<fleetd_tasks::health::Snapshot, String> + Send + Sync>;

pub const TASKS_NOT_BOUND: &str = "no task ledger is bound to this console";
const WORK_KEYS: &[&str] = &["id", "title", "owner", "priority", "ts", "labels", "continued_as", "verdict", "successor", "intent", "due"];
const SEATS_RESTING: &[&str] = &["Paused"];
const SEATS_NOT_READ: &[&str] = &["Unknown"];

pub(crate) use fleetd_infra::time::now_epoch as now_s;

fn str_of<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Where a task can stand and the words for it, the order a page lists them in.
pub(crate) const STAGES: &[(&str, &str)] = &[
    ("building", "Being worked on"), ("review", "In review"), ("landed", "Landed, waiting for its check"),
    ("todo", "Not started"), ("held", "On hold"), ("unread", "State not read"), ("abandoned", "Abandoned"),
];

pub(crate) fn task_stage(row: &Value) -> &'static str {
    let given = row.get("stage").and_then(|s| s.as_str().or_else(|| s.get(0).and_then(Value::as_str))).unwrap_or("");
    let word = [given, str_of(row, "status"), str_of(row, "state")].into_iter().find(|w| !w.is_empty()).unwrap_or("");
    let on = match word {
        "held" => "held",
        "building" | "in_progress" | "active" | "late" | "claimed" | "wip" => "building",
        "review" | "in_review" | "pr" | "proposed" => "review",
        "landed" | "merged" | "checking" | "met" => "landed",
        "todo" | "open" | "orphaned" => "todo",
        w if w.starts_with("abandoned") => "abandoned",
        _ => "unread",
    };
    if matches!(on, "building" | "todo") && hold_of(row).is_some() { "held" } else { on }
}

/// Why a task is on hold now, read as the work offers read it (`fab task standdown`). None: no hold, or it has ended.
fn hold_of(row: &Value) -> Option<String> {
    fleetd_tasks::actuator::standdown_hold(row, now_s(), fleetd_tasks::resident::idleassigned::STANDDOWN_LIFT_S).map(|(why, _)| why)
}

/// A stamp as epoch seconds: a number, a number or an ISO time in words, or a record of a touch ({"ts": ..}).
fn stamp(v: Option<&Value>) -> Option<f64> {
    match v? {
        touch @ Value::Object(_) => stamp(touch.get("ts")),
        _ => epoch_secs(v?),
    }
}

pub(crate) fn work_row(row: &Value) -> Value {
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
    let stage = task_stage(row);
    out.insert("stage".into(), json!(stage));
    if let Some(why) = hold_of(row).filter(|_| stage == "held") {
        let sd = row.get("standdown").unwrap_or(&Value::Null);
        let words = |key: &str| sd.get(key).and_then(Value::as_str).unwrap_or("").chars().take(200).collect::<String>();
        out.insert("held".into(), json!({"why": why, "by": words("by"), "ends": words("ends"), "until": sd.get("until").and_then(Value::as_f64)}));
    }
    if let Some(obj) = row.as_object() {
        if let Some(wait) = fleetd_tasks::resident::offer::is_waiting(obj, now_s()) {
            out.insert("waits".into(), json!(wait));
        }
    }
    // The newest of its stamps; a row with none says null, never an age.
    let moved = [stamp(row.get("touched")), stamp(row.get("last_updated"))].into_iter().flatten().reduce(f64::max).or_else(|| stamp(row.get("at")));
    out.insert("updated_at".into(), json!(moved));
    out.insert("last_updated".into(), row.get("last_updated").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!(moved)));
    Value::Object(out)
}

/// The ledger a row counts on: the project it names or is about, else fleet - the default project, which a fresh task store
/// files under before any project is registered (a demo install's tasks name none, and were counted as lineage).
pub(crate) fn ledger_of(row: &Value) -> String {
    let project = str_of(row, "project");
    if project.is_empty() { "fleet".to_owned() } else { project.to_owned() }
}

pub(crate) fn current_ledger(row: &Value) -> bool {
    str_of(row, "id").starts_with("task/") && ledger_of(row) == "fleet"
}

/// Whether the install keeps no fleet ledger at all: its tasks are filed under its own projects, so there is no older
/// ledger to set apart and every row is current. The Work page reads its rows the same way.
pub(crate) fn own_projects_only(rows: &[Value]) -> bool {
    !rows.iter().any(current_ledger)
}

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

/// The lists [`gate_open`] counts, or none where no open row is on one of them: another's fleet is not told of ours.
pub(crate) fn own_lists<'a>(rows: &[Value], settings: &'a ConsoleSettings) -> &'a [String] {
    let kept = |row: &Value| settings.ledger_projects.contains(&ledger_of(row));
    if rows.iter().any(kept) { &settings.ledger_projects } else { &[] }
}

/// The rows the Work page counts: `fab task list`'s own answer where the front binds it, which reads a row nobody has
/// spoken for as abandoned; else the task record.
fn work_rows(tasks: Option<&TaskRows>, live: &LiveSources) -> Result<Vec<Value>, String> {
    match live.op.as_ref() {
        Some(op) => crate::live::tasks(op).map(|(rows, _)| rows),
        None => task_rows(tasks),
    }
}

/// How many of these rows are being worked on: THE one count, on Home and on Work.
pub(crate) fn being_worked_on(rows: &[Value]) -> usize {
    rows.iter().filter(|r| task_stage(r) == "building").count()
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

pub(crate) fn read_work(tasks: Option<&TaskRows>, settings: &ConsoleSettings) -> PageData {
    match task_rows(tasks) {
        Ok(rows) => {
            let mut doc = Map::new();
            doc.insert("state".into(), json!("ok"));
            doc.insert("gate".into(), json!(gate_open(&rows, settings)));
            doc.insert("gate_projects".into(), json!(own_lists(&rows, settings)));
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
    let manifest = crate::backing::read_cached_bounded_bytes(&root.join("artifact-manifest.json"), 1 << 20).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let commit = manifest.as_ref().and_then(|m| m.get("commit")).and_then(Value::as_str).map(str::to_owned).unwrap_or(name);
    json!({"state": "ok", "commit": commit, "path": root.display().to_string(), "minted_at": manifest.as_ref().and_then(|m| m["minted_at"].as_f64())})
}

/// A seat that rests for pace answers what is asked of it: it is up, and never listed among those that are down.
fn answers(r: &Value) -> bool { fleetd_seats::wake::rest::says_answers(str_of(r, "reason")) }

/// Each seat is in one count, by the word the Agents page shows for it.
pub(crate) fn seat_bucket(global: &Path, row: &Value, now: f64) -> Option<&'static str> {
    let said = match str_of(row, "state") {
        state @ (fleetd_seats::state::CRASHED | fleetd_seats::state::CUT_OFF) => fleetd_seats::seatwords::availability(global, str_of(row, "seat"), state, now).word,
        state => state.to_owned(),
    };
    let state = said.as_str();
    if crate::pages_people_trace::says_working(state) { Some("working") }
    // Not listening, with a watch armed again or a window that is typed into: the Agents page calls it Idle.
    else if state == "Listening" || (state == fleetd_seats::state::NOT_LISTENING && crate::pages_people_trace::state_shown(state, row) == "Idle") { Some("listening") }
    else if SEATS_RESTING.contains(&state) || state == "RESTING" || answers(row) || fleetd_seats::wake::rest::says_answers(state) { Some("resting") }
    else if state == fleetd_seats::state::CRASHED { Some("down") }
    else if state == fleetd_seats::state::CUT_OFF { Some("cut_off") }
    else if SEATS_NOT_READ.contains(&state) { Some("not_read") }
    else { None }
}

/// Up: at work or listening. Home's count and a chat room's are this one.
pub(crate) fn is_up(global: &Path, row: &Value, now: f64) -> bool { matches!(seat_bucket(global, row, now), Some("working" | "listening")) }

fn seats_fact(global: &Path, seats: &PageData) -> (Value, Value, Value) {
    let Some(rows) = seats.facts.get("records").and_then(Value::as_array).filter(|_| seats.state == "ok") else {
        let why = seats.sources.first().and_then(|s| s.why.clone()).unwrap_or_else(|| "the seat roster did not read".into());
        return (json!({"state": "unknown", "why": why}), Value::Null, Value::Null);
    };
    let mut counts = Map::new();
    for key in ["working", "listening", "resting", "cut_off", "down", "not_read"] { counts.insert(key.into(), json!(0)); }
    let now = now_s() as f64;
    for row in rows {
        if let Some(b) = seat_bucket(global, row, now) {
            let n = counts[b].as_u64().unwrap_or(0) + 1;
            counts.insert(b.into(), json!(n));
        }
    }
    let cut_off: Vec<&str> = rows.iter().filter(|r| seat_bucket(global, r, now) == Some("cut_off")).map(|r| str_of(r, "seat")).collect();
    counts.insert("cut_off_seats".into(), json!(cut_off));
    counts.insert("up".into(), json!(n(&counts["working"]) + n(&counts["listening"])));
    // The agents in none of the counts above, each under the word the Agents page shows for it.
    let mut other: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for row in crate::pages_people_trace::agents_of(rows).filter(|r| seat_bucket(global, r, now).is_none()) {
        *other.entry(crate::pages_people_trace::state_shown(str_of(row, "state"), row).to_lowercase()).or_default() += 1;
    }
    counts.insert("other".into(), json!(other));
    counts.insert("state".into(), json!("ok"));
    let total = crate::pages_people_trace::agents_of(rows).count();
    counts.insert("total".into(), json!(total));
    counts.insert("left".into(), json!(rows.len() - total));
    counts.insert("own_servers".into(), json!(own_servers(seats)));
    let pick = |r: &Value| json!({"seat": str_of(r, "seat"), "state": str_of(r, "state"), "reason": str_of(r, "reason")});
    // The paused are listed beside the down; one that rests for pace answers what is asked of it, and has nothing to end.
    let down: Vec<Value> = rows.iter().filter(|r| match seat_bucket(global, r, now) {
        Some("down") => true,
        Some("resting") => SEATS_RESTING.contains(&str_of(r, "state")) && !answers(r),
        _ => false,
    }).map(pick).collect();
    let resting_answering = rows.iter().filter(|r| {
        seat_bucket(global, r, now) == Some("resting")
            && (answers(r) || fleetd_seats::wake::rest::says_answers(str_of(r, "state")))
    }).count() as u64;
    if resting_answering > 0 {
        counts.insert("resting_answering".into(), json!(resting_answering));
    }
    let not_read: Vec<Value> = rows.iter().filter(|r| SEATS_NOT_READ.contains(&str_of(r, "state"))).map(pick).collect();
    (Value::Object(counts), Value::Array(down), Value::Array(not_read))
}

fn mood_fact(seats: &PageData, store: &BackingStore) -> Value {
    let Some(rows) = seats.facts.get("records").and_then(Value::as_array).filter(|_| seats.state == "ok") else {
        return unknown_fact("the seat roster could not be read; each seat's face and dots on the Agent roster");
    };
    // A mood is one of the agents every page counts, so those that left say none.
    let here: Vec<Value> = crate::pages_people_trace::agents_of(rows).cloned().collect();
    // The counts hold what `fleet seat mood` counts: no closed agent and no stopped test one.
    let (global, now) = (store.global_dir(), fleetd_seats::record::now_epoch());
    let rests = fleetd_seats::lifecycle::rest_dir(&global);
    let counted: Vec<Value> = here.iter().filter(|r| !r.as_object().is_some_and(|r| crate::roster::has_left(r, &rests, now))).cloned().collect();
    let roll = crate::roster::mood_rollup(&counted, store.root(), &global);
    let mut out = json!({"state": "ok", "here": counted.len(), "counts": roll["counts"], "seats": roll["seats"].as_array().map_or(0, Vec::len), "stale": roll["stale"], "no_reading": roll["no_reading"]});
    if let Some(unread) = roll.get("unread").and_then(Value::as_u64).filter(|n| *n > 0) {
        out["unread"] = json!(unread);
    }
    out
}

fn mood_counts(counts: &Value) -> String {
    fleetd_seats::mood::LEVELS.iter().map(|(lvl, _, face)| format!("{face} {}", n(&counts[lvl.to_string()]))).collect::<Vec<_>>().join(" ")
}

fn on_you_fact(decisions: Option<&DecisionStore>, settings: &ConsoleSettings, by: Option<std::time::Instant>) -> Value {
    let Some(store) = decisions else { return json!({"state": "unknown", "why": "the owner's queues are not bound to this console"}) };
    store.read_on_you_tile(settings, by)
}

fn chat_fact(chat: Option<&ChatPage>, settings: &ConsoleSettings, by: Option<std::time::Instant>) -> Value {
    let Some(chat) = chat else { return json!({"state": "unknown", "why": "the chat store is not bound to this console"}) };
    let Some((data, age)) = chat.tile_by(settings, by) else { return unknown_fact("not read yet") };
    let mut fact = json!({"state": "ok", "rooms": data["rooms"], "rows": data["rows"], "not_indexed": data["not_indexed"], "newest": data["newest"]});
    if age > 0 {
        fact["at"] = json!(now_s() - age as f64);
        if let Some(spoke) = fact["newest"]["age_s"].as_u64() { fact["newest"]["age_s"] = json!(spoke + age); }
    }
    fact
}

/// Whether fleetd's own health was measured; what is wrong with it is counted beside this (read_home).
pub(crate) fn health_fact(health: &PageData) -> Value {
    match health.facts.get("status").and_then(Value::as_str) {
        Some(status @ ("ok" | "degraded")) => json!({"state": "ok", "status": status}),
        _ => {
            let reason = health.facts.get("reasons").and_then(|r| r[0].as_str());
            let why = reason.or_else(|| health.sources.first().and_then(|s| s.why.as_deref())).unwrap_or("fleetd's health was not measured");
            // Nothing has run yet on a new install, which is no fault.
            let all = |r: &Value| r.as_array().is_some_and(|a| a.iter().all(|w| w.as_str().is_some_and(|w| w.contains(": nothing yet"))));
            if why.contains(": nothing yet") && health.facts.get("reasons").is_none_or(all) { json!({"state": "unknown", "why": why, "absent": true}) } else { unknown_fact(why) }
        }
    }
}

fn share_left(pool: &Value) -> Option<f64> {
    pool.get("left_pct").and_then(Value::as_f64).map(|left| crate::look_supply::share(left, pool.get("capacity_pct").and_then(Value::as_f64)))
}

fn pool_share(pool: &Value) -> Option<Value> {
    let name = [str_of(pool, "name"), str_of(pool, "family")].into_iter().find(|n| !n.is_empty()).unwrap_or("a pool with no name");
    share_left(pool).map(|share| json!({"name": name, "family": str_of(pool, "family"), "share_pct": share}))
}

fn unknown_fact(why: impl AsRef<str>) -> Value { json!({"state": "unknown", "why": why.as_ref()}) }

/// The fact of a source that did not read, with `absent` when it is not there at all: nothing has happened yet.
fn unread_fact(why: &str, said: String) -> Value {
    let absent = why == ReadError::NotFound.to_string()
        || why == crate::estate_readers::NO_MACHINES_YET
        || why == crate::estate_readers::NO_ACCOUNTS_YET;
    if absent { json!({"state": "unknown", "why": said, "absent": true}) } else { unknown_fact(said) }
}

pub(crate) fn page_fact(store: &BackingStore, cache: &crate::cache::PageCache, settings: &ConsoleSettings, key: &str, fold: impl FnOnce(Value) -> Value) -> Value {
    let Some(page) = crate::registry::served_page(key) else { return unknown_fact(format!("unknown page {key}")); };
    // These three pages hold the read itself, with nothing added, so Home shares their hold both ways: its own refill every
    // 15 s does not read their files again before their own TTL.
    let hold = matches!(key, "nodes" | "map" | "quota").then(|| (cache, settings.page_ttl_s(key))).filter(|(_, ttl)| *ttl > 0.0);
    let held = hold.and_then(|(c, ttl)| c.get(key, ttl)).map(|(held, _)| held);
    let mut data = held.unwrap_or_else(|| {
        let fresh = crate::cache::Held::from(store.read_page(page, &Map::new()));
        if let Some((c, _)) = hold { c.put(key.to_owned(), fresh.clone()); }
        fresh
    }).into_inner();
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

const NO_AI_ACCOUNT: &str = "no AI account read yet";

pub(crate) fn own_servers(seats: &PageData) -> bool {
    let rows = seats.facts.get("records").and_then(Value::as_array).filter(|_| seats.state == "ok").map_or(&[][..], Vec::as_slice);
    let mut here = crate::pages_people_trace::agents_of(rows).filter_map(Value::as_object).peekable();
    here.peek().is_some() && here.all(|r| fleetd_seats::proxytriple::direct_endpoint(r).is_some())
}

/// Whether the accounts document that read names no account and no pool.
pub(crate) fn no_account(doc: &Value) -> bool {
    let empty = |v: &Value| v.as_array().is_none_or(Vec::is_empty);
    doc["state"] == "ok" && empty(&doc["pools"]) && empty(&doc["accounts"]) && empty(&doc["accounts"]["rows"])
}

fn reboot_fact(store: &BackingStore) -> Value {
    match read_json_document(&store.global_path("reboot-plan.json"), store.limits().max_json_document_bytes) {
        Err(ReadError::NotFound) => json!({"state": "ok", "saved": false, "next": "no plan saved; every agent that was up comes back as it was"}),
        Err(w) => unknown_fact(w.to_string()),
        Ok((Value::Object(obj), _)) => {
            let (used, preset) = (obj.get("used_at").is_some_and(|v| !v.is_null()), obj.get("preset").and_then(Value::as_str).unwrap_or("custom"));
            let label = crate::owner_reads::reboot_plan_label(preset);
            let listed = obj.get("seats").and_then(Value::as_object).map_or(0, Map::len);
            let next = if used { format!("the last plan ({label}) already ran; your agents come back as they were") } else { format!("{label}: {listed} agent{} listed", plural(listed)) };
            json!({"state": "ok", "saved": !used, "next": next})
        }
        Ok(_) => unknown_fact("reboot plan is not a JSON object"),
    }
}

fn read_extra_tiles(store: &BackingStore, settings: &ConsoleSettings, live: &LiveSources, cache: &crate::cache::PageCache, facts: &mut Map<String, Value>) {
    facts.insert("projects".into(), page_fact(store, cache, settings, "projects", |d| crate::projects::home_counts(store, &d)));
    facts.insert("map".into(), page_fact(store, cache, settings, "map", |d| {
        let mut unread: Vec<String> = d.get("unanswered").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().or_else(|| v.get("source").and_then(Value::as_str)).map(str::to_owned)).collect();
        if unread.is_empty() { unread = d.get("sources").and_then(Value::as_array).into_iter().flatten().filter(|s| s.get("readable").and_then(Value::as_bool) == Some(false) && s["state"] != fleetd_store::map_index::STATE_NOT_SET_UP).filter_map(|s| s.get("source").and_then(Value::as_str).map(str::to_owned)).collect(); }
        json!({"state": "ok", "regions": d.get("regions").and_then(Value::as_array).map_or(0, Vec::len), "unread": unread})
    }));
    facts.insert("settings".into(), if let Some(data) = crate::live::read("settings", live, settings, &Map::new()) {
        if data.state == "ok" { json!({"state": "ok", "keys": data.facts.get("keys").and_then(Value::as_u64).unwrap_or(0), "not_default": data.facts.get("not_default").and_then(Value::as_u64).unwrap_or(0)}) }
        else { unknown_fact(data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("settings product did not read")) }
    } else {
        page_fact(store, cache, settings, "settings", |d| match (d.get("keys").and_then(Value::as_u64), d.get("not_default").and_then(Value::as_u64)) {
            (Some(k), Some(nd)) => json!({"state": "ok", "keys": k, "not_default": nd}),
            _ => {
                let rows = d.get("products").and_then(|p| p.get("fleet")).and_then(Value::as_array).or_else(|| d.get("rows").and_then(Value::as_array)).map_or(&[][..], Vec::as_slice);
                json!({"state": "ok", "keys": rows.len(), "not_default": rows.iter().filter(|r| !matches!(str_of(r, "source"), "" | "default")).count()})
            }
        })
    });
    facts.insert("nodes".into(), page_fact(store, cache, settings, "nodes", |d| node_counts(&d)));
}

/// Home's supply tile, over the pools as Capacity lists them: its week's rooms folded into one by the same board read.
fn supply_tile(store: &BackingStore, settings: &ConsoleSettings, cache: &crate::cache::PageCache, board: Result<Arc<Value>, String>, facts: &mut Map<String, Value>) {
    let mut supply = page_fact(store, cache, settings, "quota", |mut d| {
        if let Some(pools) = d.get_mut("pools").and_then(Value::as_array_mut) { crate::live::fold_week(pools, board); }
        supply_counts(&d)
    });
    // A brand-new install with zero seats has no accounts.json yet (`absent: true`). Once any seat
    // exists, missing accounts.json is no longer an innocent fresh-install absence: strip `absent`
    // so Home reports "not read: supply".
    let has_seats = facts.get("seats").is_none_or(|s| s["state"] != "ok" || n(&s["total"]) > 0);
    // An account that is set up, or a file of them that does not read, is said whatever the agents use.
    if (supply["absent"] == true || supply["no_account"] == true) && facts.get("seats").is_some_and(|s| s["own_servers"] == true) {
        supply = json!({"state": "ok", "own_servers": true});
    } else if has_seats {
        if let Some(obj) = supply.as_object_mut() {
            obj.remove("absent");
        }
    }
    facts.insert("supply".into(), supply);
}

/// The boxes counted from the /nodes page's own document: THE one count of them, on Home.
pub(crate) fn node_counts(d: &Value) -> Value {
    if d["off"].is_string() { return json!({"state": "ok", "total": 0, "off": d["off"]}); }
    let rows = d.get("nodes").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let up: Vec<&Value> = rows.iter().filter(|r| str_of(r, "state") == "UP").collect();
    let names = |wanted: &dyn Fn(&str) -> bool| -> Vec<&str> { rows.iter().filter(|r| wanted(str_of(r, "state"))).map(|r| str_of(r, "host")).collect() };
    // MAINT is a machine somebody took out of the pool on purpose: held, never down. Which state is down, Machines says.
    let (held, down) = (names(&|s| s == "MAINT"), names(&crate::nodes_page::is_down));
    let cores_read = up.iter().filter(|r| r["free"]["cores"].is_number()).count();
    let free: f64 = up.iter().filter_map(|r| r.get("free").and_then(|f| f.get("cores")).and_then(Value::as_f64)).sum();
    // The queue is fab's count, never a guessed zero and never the readable row list's length (that list holds only
    // what this binding may read): read_nodes folds it from the vitals document's fab_queue; an unread one carries
    // its why. `queued` is inserted only when the queue read ok and carries a number, so an UNKNOWN queue leaves it
    // out (the tile says "queued unknown") rather than disagreeing with its own HTML by saying 0.
    let queue = d.get("queue").cloned().unwrap_or_else(|| json!({"state": "UNKNOWN", "why": "no fab queue read on this console"}));
    let mut nodes = json!({"state": "ok", "up": up.len(), "total": rows.len(), "free_cores": free, "cores_read": cores_read, "held": held, "down": down, "at": d.get("at"), "queue": queue});
    if let Some(c) = queue.get("queued").filter(|_| queue["state"] == "ok") { nodes["queued"] = c.clone(); }
    nodes
}

/// Home's supply: how many pools there are, and what is left in the ones that carry the work.
fn supply_counts(d: &Value) -> Value {
    let pools = d.get("pools").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let read = || pools.iter().filter(|p| str_of(p, "state") != "UNKNOWN");
    let shared = read().next().map_or(Value::Null, |p| json!({"name": str_of(p, "name"), "left_pct": p.get("left_pct").cloned().unwrap_or(Value::Null), "share_pct": share_left(p), "says": str_of(p, "says"), "family": str_of(p, "family")}));
    // Only a pool somebody draws on now can frighten him: an idle pool near its end stops no work.
    let in_use = |p: &&Value| p.get("draw").and_then(Value::as_array).into_iter().flatten().any(|a| a["use_pct_per_h"].as_f64().is_some_and(|r| r > 0.0));
    let lowest = read().filter(in_use).filter_map(pool_share).min_by(|a, b| a["share_pct"].as_f64().unwrap_or(0.0).total_cmp(&b["share_pct"].as_f64().unwrap_or(0.0)));
    // The pool the Claude seats share; a single account beside it is not that pool.
    let claude = read().filter(|p| str_of(p, "family") == "anthropic" && str_of(p, "scope") != "detail").find_map(pool_share);
    // One pool for each family somebody draws on: the one its agents share, else its lowest.
    let mut families: Vec<(&str, Value)> = Vec::new();
    let mut used: Vec<&Value> = read().filter(in_use).filter(|p| share_left(p).is_some()).collect();
    used.sort_by(|a, b| (str_of(a, "scope") == "detail").cmp(&(str_of(b, "scope") == "detail")).then(share_left(a).unwrap_or(0.0).total_cmp(&share_left(b).unwrap_or(0.0))));
    for pool in used {
        if families.iter().any(|(family, _)| *family == str_of(pool, "family")) { continue; }
        let Some(mut row) = pool_share(pool) else { continue };
        if let Some(refill_h) = crate::capacity_page::Outlook::of(pool).short_refill_h() {
            row["short"] = json!(true);
            row["refill_at"] = json!(refill_h.map(|h| now_s() + h * 3600.0));
        }
        families.push((str_of(pool, "family"), row));
    }
    let families: Vec<Value> = families.into_iter().map(|(_, row)| row).collect();
    let budgets = crate::live::budgets(pools);
    let spent = budgets.iter().filter(|b| b.iter().all(|p| crate::capacity_page::pool_empty(p))).count();
    let unread = budgets.iter().filter(|b| b.iter().any(|p| crate::capacity_page::Outlook::of(p).left.is_none())).count();
    json!({"state": "ok", "families": families, "pools": budgets.len(), "spent": spent, "unread": unread, "shared": shared, "lowest": lowest, "claude": claude, "no_account": no_account(d)})
}

/// Home's count of open work, the rows Work lists.
fn work_counts(rows: &[Value], settings: &ConsoleSettings) -> Value {
    let doing = being_worked_on(rows);
    json!({"state": "ok", "open": rows.len(), "doing": doing, "gate": gate_open(rows, settings), "gate_projects": own_lists(rows, settings)})
}

/// Every open row the Work page holds, as its reader keeps them (live.rs `work`, or [`read_work`]).
fn held_rows(work: &PageData) -> Option<&[Value]> {
    let rows = work.facts.get("rows").or_else(|| work.facts.get("document")?.get("tasks"));
    rows.and_then(Value::as_array).filter(|_| work.state == "ok").map(Vec::as_slice)
}

/// Facts the running release says itself.
pub(crate) fn own_facts(store: &BackingStore, facts: &mut Map<String, Value>) {
    facts.insert("release".into(), release_fact());
    facts.insert("pages".into(), crate::registry::pages_json());
    facts.insert("page_groups".into(), crate::registry::page_groups_json());
    facts.insert("experimental_pages".into(), crate::registry::experimental_pages_json());
    if let Some(Value::Object(obj)) = crate::backing::read_cached_bounded_bytes(&store.run_path("artifact-manifest.json"), 1 << 20).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        if let Some(notes @ Value::Array(_)) = obj.get("notes") { facts.insert("notes".into(), notes.clone()); }
        if let (Some(art), Some(rel)) = (obj.get("artifact").and_then(Value::as_str).filter(|s| !s.is_empty()), facts.get_mut("release").and_then(Value::as_object_mut)) { rel.insert("artifact".into(), json!(art)); }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_home(
    store: &BackingStore, settings: &ConsoleSettings, chat: Option<&ChatPage>, decisions: Option<&DecisionStore>,
    seat_walk: Option<&dyn crate::seat_walk::SeatWalk>,
    child_census: Option<&dyn crate::seat_walk::ChildCensus>,
    roster_sources: Option<&crate::seat_walk::RosterSources>,
    tasks: Option<&TaskRows>, task_health: Option<&TaskHealth>, live: &LiveSources,
    cache: &crate::cache::PageCache,
    refill: Option<&crate::http::SeatsRefill<'_>>,
    mut front: PageData,
) -> PageData {
    let mut facts = Map::new();
    let began = std::time::Instant::now();
    let mut laps: Vec<(&str, f64)> = Vec::new();
    let mut lap = |part: &'static str| laps.push((part, began.elapsed().as_secs_f64()));
    fresh_tiles(store, settings, chat, decisions, &mut facts);
    lap("queues and rooms");
    let seat_data = crate::http::held_seats(cache, settings, store, seat_walk, child_census, roster_sources, refill);
    lap("agents");
    let (seats, down, not_read) = seats_fact(&store.global_dir(), &seat_data);
    facts.insert("seats".into(), seats);
    // Agents from the last front's read date the draw (http.rs stamp).
    if let Some(at) = seat_data.facts.get("kept_at") { facts.insert("kept_at".into(), at.clone()); }
    // Health's own count of the same front reading and the same seats (crate::health_page), taken before any word is
    // hidden.
    let mut health = health_fact(&front);
    if seat_walk.is_some() || store.root().join("seats").is_dir() {
        crate::health_page::attach_ops(store, &mut front, &seat_data);
    }
    let (wrong, dark) = crate::health_page::counts(&front);
    (health["wrong"], health["dark"]) = (json!(wrong), json!(dark));
    facts.insert("health".into(), health);
    facts.insert("mood".into(), mood_fact(&seat_data, store));
    facts.insert("down".into(), down);
    facts.insert("not_read".into(), not_read);
    // The task rows once for the tiles that read them: the ones the Work page holds, else one read of the record.
    let held = cache.get("work", settings.work_ttl_s).map(|(held, _)| held);
    let read = match held.as_deref().and_then(held_rows) {
        Some(rows) => Ok(std::borrow::Cow::Borrowed(rows)),
        None => work_rows(tasks, live).map(std::borrow::Cow::Owned),
    };
    facts.insert("said_twice".into(), crate::said_twice::fact(store, settings, read.as_deref().ok().unwrap_or(&[])));
    let mut work = read.map_or_else(|why| json!({"state": "unknown", "why": why}), |rows| work_counts(&rows, settings));
    if let Some(Ok(snap)) = task_health.map(|th| th()) {
        if let Some(obj) = work.as_object_mut() {
            obj.insert("ends_look_owed".into(), json!(snap.all.ends_look_owed()));
            if let Some(age) = snap.all.ends_look_owed_oldest_age_s() {
                obj.insert("ends_look_owed_oldest_age_s".into(), json!(age));
            }
            obj.insert("ends_waiting_for_event".into(), json!(snap.all.ends_waiting_for_event()));
        }
    }
    facts.insert("work".into(), work);
    lap("health and tasks");
    read_extra_tiles(store, settings, live, cache, &mut facts);
    lap("other tiles");
    // A slow read says where its time went: the seconds gone when each part ended.
    if began.elapsed().as_secs_f64() > 2.0 { eprintln!("console: Home was read slowly, seconds at the end of each part: {laps:?}"); }
    facts.insert("main".into(), crate::ops_readings::main_fact(&store.global_dir(), live.op.as_ref()));
    facts.insert("not_read_here".into(), json!([]));
    own_facts(store, &mut facts);
    facts.insert("read_at".into(), json!(now_s()));
    PageData::ready(home_reports(&facts), facts)
}

/// How long a draw somebody waits for gives Home's own readings that can stand behind another's work.
const TILES_WAIT: std::time::Duration = std::time::Duration::from_millis(120);

/// Home's tiles read on every draw, its held answer or not: the owner's queues, the room census and the next-reboot plan.
fn fresh_tiles(store: &BackingStore, settings: &ConsoleSettings, chat: Option<&ChatPage>, decisions: Option<&DecisionStore>, facts: &mut Map<String, Value>) {
    let began = std::time::Instant::now();
    let mut laps: Vec<(&str, u128)> = Vec::new();
    let mut lap = |part: &'static str| laps.push((part, began.elapsed().as_millis()));
    // A draw somebody waits for gives these their time together, and then takes what was read before.
    let by = crate::engine_lands::waited().then(|| began + TILES_WAIT);
    facts.insert("on_you".into(), on_you_fact(decisions, settings, by));
    lap("on you");
    facts.insert("chat".into(), chat_fact(chat, settings, by));
    lap("chat");
    facts.insert("asks_late".into(), decisions.map_or_else(|| unknown_fact(TASKS_NOT_BOUND), |d| d.read_asked(settings, by)));
    lap("late asks");
    facts.insert("reboot".into(), reboot_fact(store));
    lap("reboot plan");
    facts.insert("lands".into(), lands_fact(store));
    lap("landings");
    // He waits for these: a draw over the bar of a page (250 ms) says which of them took it.
    if began.elapsed().as_millis() > 150 {
        // The same read runs on a held draw, and in a whole read that the page's fill threads make behind it.
        let who = if std::thread::current().name() == Some("fleetd-console-fill") { "behind the page, nobody waiting" } else { "on a draw somebody waits for" };
        eprintln!("console: Home's own tiles were read {who}, ms at the end of each: {laps:?}");
    }
}

fn lands_fact(store: &BackingStore) -> Value {
    match crate::estate_readers::land_summary(store) {
        Ok(s) => json!({"state": "ok", "at": now_s(), "day": s.day, "hour": s.hour, "repos": s.repos, "partial": s.stopped.is_some(), "stopped": s.stopped, "newest_age_s": s.newest.map(|(age, _)| age)}),
        Err(why) if why == crate::engine_lands::STILL_READING => json!({"state": "unknown", "why": why, "pending": true}),
        Err(why) => unread_fact(&why, format!("the land ledger did not read: {why}")),
    }
}

/// Home brought up to this draw: a held one has its fresh tiles read again; every one has its pools folded by the board
/// read Capacity folds them by. Its sources are said over what it now carries.
#[allow(clippy::too_many_arguments)]
pub(crate) fn refresh_held_home(
    held: PageData, store: &BackingStore, settings: &ConsoleSettings, chat: Option<&ChatPage>, decisions: Option<&DecisionStore>,
    cache: &crate::cache::PageCache, board: Result<Arc<Value>, String>, from_hold: bool,
) -> PageData {
    let mut facts = held.facts;
    if from_hold {
        // The draw does not wait for the landing log: what is held is counted, and dated as old as it is.
        let ((), behind) = crate::engine_lands::beside(|| fresh_tiles(store, settings, chat, decisions, &mut facts));
        if let Some(l) = facts.get_mut("lands").filter(|l| behind > 0 && l["state"] == "ok") {
            l["at"] = json!(now_s() - behind as f64);
            if let Some(age) = l["newest_age_s"].as_u64() { l["newest_age_s"] = json!(age.saturating_sub(behind)); }
        }
    }
    supply_tile(store, settings, cache, board, &mut facts);
    PageData::ready(home_reports(&facts), facts)
}

/// A source that read, or is being read. A new install has no land, no machine and no AI account yet, which is no
/// fault; every other source is always there.
fn answered(key: &str, fact: &Value) -> bool {
    fact["state"] == "ok" || fact["pending"] == true || (matches!(key, "health" | "lands" | "nodes" | "supply") && fact["absent"] == true)
}

fn home_reports(facts: &Map<String, Value>) -> Vec<SourceReport> {
    ["release", "on_you", "chat", "seats", "work", "projects", "lands", "map", "reboot", "supply", "mood", "settings", "nodes"].iter().map(|k| {
        let fact = facts.get(*k).unwrap_or(&Value::Null);
        if answered(k, fact) { SourceReport::ready(k, Path::new("<bound reader>"), true, 0) }
        else { SourceReport::unknown(k, Path::new("<bound reader>"), true, fact["why"].as_str().unwrap_or("")) }
    }).collect()
}

fn tile(href: &str, label: &str, big: &str, sub: &str, warn: bool) -> String {
    // console_homegrid.js saves tile order and hidden tiles by these keys (fleet.home.tiles.v1): a new caption keeps its old key.
    let key = match label {
        "Agents at work" => "Seats at work",
        "Landing speed" => "Lane speed",
        "Agents" => "Seats",
        "This console" => "This fleetd",
        "Next restart" => "Next reboot",
        "Things you asked for" => "Your asks late",
        "AI budget left" => "Supply",
        _ => label,
    };
    crate::pages_b1::keyed_tile(href, key, label, big, sub, warn)
}

fn unread_tile(href: &str, label: &str, fact: &Value) -> String {
    // A question mark leaves a newcomer asking what it stands for: the tile says it was not read, and its sub line
    // says why, or that the source gave no reason.
    tile(href, label, "not read", fact["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("its source did not read"), true)
}

/// A tile whose source a new install does not have yet: `words` say so, and only a source that is there and does not read is
/// drawn as one that was not read.
fn later_tile(href: &str, label: &str, fact: &Value, words: &str, draw: impl FnOnce(&Value) -> (String, String, bool)) -> String {
    if let Some(off) = fact["off"].as_str() { tile(href, label, "not set up", off, false) }
    else if fact["absent"] == true { tile(href, label, "none yet", words, false) }
    else if fact["pending"] == true { tile(href, label, "counting...", "the record of landings is being read", false) }
    else { opt_tile(href, label, fact, draw) }
}

/// What is left of the AI accounts; no tile where every agent has a model server of its own and no account is there.
fn budget_tile(supply: &Value, draw: impl FnOnce(&Value) -> (String, String, bool)) -> String {
    if supply["own_servers"] == true { String::new() } else { later_tile("/capacity", "AI budget left", supply, NO_AI_ACCOUNT, draw) }
}

fn opt_tile(href: &str, label: &str, fact: &Value, draw: impl FnOnce(&Value) -> (String, String, bool)) -> String {
    if fact["state"] == "ok" { let (big, sub, warn) = draw(fact); tile(href, label, &big, &sub, warn) } else { unread_tile(href, label, fact) }
}

fn n(v: &Value) -> u64 { v.as_u64().unwrap_or(0) }

/// Home's own tabs; the menu's Home row (crate::navplan::ROWS) draws them, then the pages it holds.
pub(crate) const TABS: [(&str, &str); 2] = [("now", "Now"), ("all", "All tiles")];
/// A held number older than this says its age.
const AGE_SHOWN_S: f64 = 60.0;
/// How many reasons stand under "Needs attention".
const REASONS_SHOWN: usize = 3;
/// How many agents Home tells how it is going with, and of how many it looks whether they said something; each may cost a
/// read of its transcript.
pub(crate) const AGENTS_SHOWN: usize = 5;
pub(crate) const AGENTS_READ: usize = 12;
/// A pool with less than this left warns.
const POOL_LOW_PCT: f64 = 10.0;

/// Whether this address is Home's first screen, the one that tells what its agents said.
pub(crate) fn shows_now(query: &Map<String, Value>) -> bool {
    query.get("tab").and_then(Value::as_str) != Some("words") && crate::look::tab_on(&TABS, query) == TABS[0].0
}

/// Home: what waits for him, how it is going, what is left and what is wrong, on one screen; every tile behind its own tab.
/// `going` is Some only for a reader who is signed in; without it the screen names no agent's word and no task.
pub(crate) fn draw_home(data: &PageData, door: Option<&str>, query: &Map<String, Value>, settings: &ConsoleSettings, going: Option<&Vec<Going>>) -> String {
    let on = crate::look::tab_on(&TABS, query);
    // The words have an address and no tab of their own: a link at the foot of Home leads there.
    if query.get("tab").and_then(Value::as_str) == Some("words") {
        return format!("{}{}", crate::navplan::strip("home", "/", &Map::new(), true), crate::look::sheet("words", &words_tab()));
    }
    let body = match going {
        _ if on == "all" => draw_all_tiles(data, door, going.is_some()),
        Some(going) => draw_going(&data.facts, settings, going, now_s()),
        None => draw_now(&data.facts, settings, now_s()),
    };
    let body = body + r#"<p class="sub"><a class="lone" href="/?tab=words">What fleet's words mean</a></p>"#;
    format!("{}{}", crate::navplan::strip("home", "/", query, true), crate::look::sheet(on, &body))
}

/// Fleet's own words for a reader who never saw it, as docs/fleet/NEW_AGENT_GUIDE.md says them to an agent.
fn words_tab() -> String {
    const WORDS: [(&str, &str); 16] = [
        ("fleet", "the program that runs your agents on your computers; this console is its window."),
        ("Seat", "an agent's lasting name, key and inbox. Its sessions end; the seat stays."),
        ("Lane", "one agent or helper that runs; a branch of the code is called a branch."),
        ("Room", "a conversation the agents of a project share. A private chat goes to one agent."),
        ("Meld", "a meeting: a room where two or more agents settle one question."),
        ("Box", "a computer that fleet runs work on."),
        ("Held", "kept for somebody. A held branch has an agent on it; a held box keeps some or all of its room for one job."),
        ("Pool", "accounts of one AI company that are spent together."),
        ("Pane", "the terminal window an agent works in."),
        ("Helper", "a second agent that a seat starts for one job; it ends with the job."),
        ("Landed", "a change that is now part of a project's main code."),
        ("Late", "past the day it was promised for."),
        ("In maintenance", "a computer taken out of work on purpose, until somebody brings it back."),
        ("Codex", "OpenAI's coding program, and the accounts it runs on."),
        ("Claude max", "Anthropic's largest Claude plan, and the accounts on it."),
        ("Task numbers", "task/24024 is one line in fleet's list of work; the number is its name."),
    ];
    let lines: String = WORDS.iter().map(|(word, says)| format!("<li><b>{word}</b>: {}</li>", esc(says))).collect();
    format!("<h2>What fleet's words mean</h2><ul class=\"lines\">{lines}</ul>")
}

/// "; read 15m ago" when the number is older than a minute, else nothing.
fn read_age(at: &Value, now: f64) -> String {
    match at.as_f64().map(|at| now - at) {
        Some(age) if age > AGE_SHOWN_S => format!("; read {} ago", ago_words(age as u64)),
        _ => String::new(),
    }
}

/// Health's count, a link to it; "nothing is wrong" is said only over a count that read as zero.
fn verdict(health: &Value, troubles: &[String]) -> String {
    let link = |words: String| format!("<a href=\"/health\">{words}</a>.");
    let things = |k: u64, what: &str| format!("{k} thing{} {} {what}", plural(k as usize), if k == 1 { "is" } else { "are" });
    match (health["wrong"].as_u64(), health["dark"].as_u64()) {
        (Some(0), Some(0)) if troubles.is_empty() => "Nothing here reads as wrong.".to_owned(),
        (Some(0), Some(0)) => String::new(),
        (Some(0), Some(dark)) => link(things(dark, "not known")),
        (Some(wrong), _) => link(things(wrong, "wrong")),
        _ => link("Health was not read".to_owned()),
    }
}

/// How old the held numbers are, small, where that is more than a minute.
fn small_age(at: &Value, now: f64) -> String {
    read_age(at, now).strip_prefix("; ").map_or_else(String::new, |a| format!(" <small>{a}</small>"))
}

fn look_owed_note(w: &Value) -> String {
    let parts = fleetd_tasks::health::look_owed_parts(n(&w["ends_look_owed"]), w["ends_look_owed_oldest_age_s"].as_u64(), n(&w["ends_waiting_for_event"]));
    if parts.is_empty() {
        String::new()
    } else {
        format!("; {}", parts.join("; "))
    }
}

/// Home for him: what waits, how it is going with the agents he talks to, what is left, what landed and what is wrong.
fn draw_going(f: &Map<String, Value>, settings: &ConsoleSettings, going: &[Going], now: f64) -> String {
    let fact = |key: &str| f.get(key).unwrap_or(&Value::Null);
    let troubles = troubles(f);
    let mut out = on_you_line(fact("on_you"), settings, now, fact("asks_late"), !troubles.is_empty());
    out.push_str(&crate::look_home::going(going, fact("seats")));
    let mut facts_row: Vec<(&str, Vec<String>)> = if fact("supply")["own_servers"] == true { Vec::new() } else { vec![("AI left", ai_left(fact("supply"), settings, now))] };
    facts_row.extend([
        ("Landed", vec![landed_words(fact("lands"), fact("read_at"), now)]),
        ("Climbs", vec![r#"<a href="/climbs">each goal, its number and the next step</a>"#.to_owned()]),
    ]);
    let w = fact("work");
    if w["state"] == "ok" && (n(&w["ends_look_owed"]) > 0 || n(&w["ends_waiting_for_event"]) > 0) {
        facts_row.push((
            "Tasks",
            vec![format!(
                "<a href=\"/work\">{} open{}</a>",
                n(&w["open"]),
                esc(&look_owed_note(w))
            )],
        ));
    }
    out.push_str(&crate::look_home::facts(&facts_row));
    out.push_str(&crate::ops_readings::old_red_sentence(fact("main"), now, &fleetd_infra::time::Zone::local()));
    let health = fact("health");
    out.push_str(&format!("<p id=\"fleet-state\">{}{}</p>", verdict(health, &troubles), small_age(fact("read_at"), now)));
    // Health's count says these too; where it counts nothing they are named here.
    if health["wrong"].as_u64().is_none_or(|wrong| wrong == 0) && !troubles.is_empty() { out.push_str(&crate::look_home::reasons(&troubles, REASONS_SHOWN)); }
    out
}

/// What is left with each AI family in use, and when one that will not last refills.
fn ai_left(supply: &Value, settings: &ConsoleSettings, now: f64) -> Vec<String> {
    let link = |words: &str| format!("<a href=\"/capacity\">{}</a>", esc(words));
    if supply["absent"] == true { return vec![link(NO_AI_ACCOUNT)]; }
    if supply["state"] != "ok" { return vec![link("not read")]; }
    if n(&supply["pools"]) == 0 { return vec![link(NO_AI_ACCOUNT)]; }
    let in_use = supply["families"].as_array().map_or(&[][..], Vec::as_slice);
    let main = [&supply["claude"], &supply["shared"]].into_iter().find(|p| p["share_pct"].is_number());
    let shown: Vec<&Value> = if in_use.is_empty() { main.into_iter().collect() } else { in_use.iter().collect() };
    if shown.is_empty() { return vec![link(NO_AI_ACCOUNT)]; }
    shown.into_iter().map(|p| {
        let refill = match p["refill_at"].as_f64() {
            Some(at) => format!(", refills {}", crate::decisions::owner_when(&(at as i64).to_string(), &crate::decisions::owner_zone(settings), now as i64)),
            None if p["short"] == true => ", when it refills was not read".to_owned(),
            None => String::new(),
        };
        format!("{}{}", link(&format!("{} {:.0}%", plan_name(str_of(p, "name")), p["share_pct"].as_f64().unwrap_or(0.0))), esc(&refill))
    }).collect()
}

fn landed_words(lands: &Value, read_at: &Value, now: f64) -> String {
    let words = if lands["absent"] == true { "nothing yet".to_owned() }
        else if lands["pending"] == true { "counting...".to_owned() }
        else if lands["state"] != "ok" { "not read".to_owned() }
        else {
            let (least, held) = (if stopped_words(lands).is_some() { "at least " } else { "" }, read_age(&lands["at"], now));
            let said = match (n(&lands["hour"]), lands["newest_age_s"].as_u64()) {
                (0, Some(age)) => format!("{least}0 in the last hour, the newest {} ago", ago_words(age.saturating_add(lands["at"].as_f64().or(read_at.as_f64()).map_or(0, |at| (now - at).max(0.0) as u64)))),
                (hour, _) => format!("{least}{hour} in the last hour"),
            };
            said + &held
        };
    format!("<a href=\"/landed\">{words}</a>")
}

/// Home for a reader who is not signed in.
fn draw_now(f: &Map<String, Value>, settings: &ConsoleSettings, now: f64) -> String {
    let fact = |key: &str| f.get(key).unwrap_or(&Value::Null);
    let troubles = troubles(f);
    let mut out = on_you_line(fact("on_you"), settings, now, &Value::Null, !troubles.is_empty());
    let health = fact("health");
    let (verdict, age) = (verdict(health, &troubles), small_age(fact("read_at"), now));
    let (word, who) = if fact("seats")["state"] != "ok" { ("Not known.", "The agents were not read.".to_owned()) } else {
        // The Agents page's own sentence.
        let count = |key: &str| n(&fact("seats")[key]) as usize;
        let said = format!("{} and {}.", crate::look_seats::counted(count("working"), "agent", "agents", "at work now"), crate::look_seats::counted(count("listening"), "", "", "idle"));
        if count("working") == 0 { ("Quiet.", said.replacen('n', "N", 1)) } else { ("At work.", said) }
    };
    let warn = !troubles.is_empty() || health["wrong"].as_u64() != Some(0);
    out.push_str(&crate::look_home::headline("fleet-state", word, &format!("{who} {verdict}{age}"), warn));
    out.push_str(&crate::ops_readings::old_red_sentence(fact("main"), now, &fleetd_infra::time::Zone::local()));
    if !troubles.is_empty() {
        out.push_str(&crate::look_home::reasons(&troubles, REASONS_SHOWN));
    }
    out.push_str(&crate::said_twice::line(fact("said_twice"), false));
    out.push_str(&mood_line(fact("mood")));

    let held = read_age(fact("read_at"), now);
    let mut tiles = opt_tile("/seats", "Agents up", fact("seats"), |s| {
        (format!("{} at work", n(&s["working"])), format!("of {}; {}{held}", n(&s["total"]), agents_words(s)), n(&s["down"]) > 0)
    });
    tiles.push_str(&later_tile("/landed", "Landed in 24 h", fact("lands"), "no change has landed here yet", |l| {
        // The newest land was this old when it was read; it has aged since.
        // The count is of this draw, or else of the page's own read.
        let at = if l["at"].is_number() { &l["at"] } else { fact("read_at") };
        let (since, held) = (at.as_f64().map_or(0, |at| (now - at).max(0.0) as u64), read_age(at, now));
        let newest = l["newest_age_s"].as_u64().map_or_else(|| "none on file".to_owned(), |a| format!("newest {} ago", ago_words(a.saturating_add(since))));
        match stopped_words(l) {
            Some(stopped) => (format!("{}+", n(&l["day"])), format!("{stopped}{held}"), true),
            None => (n(&l["day"]).to_string(), format!("{newest}{held}"), false),
        }
    }));
    tiles.push_str(&opt_tile("/on-you?tab=asked", "Things you asked for", fact("asks_late"), |a| {
        let (big, sub, warn) = asked_words(a);
        let held = if a["at"].is_number() { read_age(&a["at"], now) } else { held.clone() };
        (big, format!("{sub}{held}"), warn)
    }));
    tiles.push_str(&opt_tile("/work", "Open work", fact("work"), |w| (n(&w["open"]).to_string(), format!("{} being worked on{}{held}", n(&w["doing"]), look_owed_note(w)), false)));
    tiles.push_str(&later_tile("/nodes", "Machines", fact("nodes"), "no machine has reported yet", |nd| {
        let (up, down, away) = (n(&nd["up"]), listed(&nd["down"]), listed(&nd["held"]).len());
        // The capacity snapshot has its own clock: say the older of the two ages.
        let age = match read_age(&nd["at"], now) { own if own.is_empty() => held.clone(), own => own };
        (format!("{up} up"), format!("{away} in maintenance, {} down; {}{age}", down.len(), free_cores_words(nd)), !down.is_empty())
    }));
    tiles.push_str(&budget_tile(fact("supply"), |s| {
        if n(&s["pools"]) == 0 { return ("none yet".into(), format!("{NO_AI_ACCOUNT}{held}"), false); }
        let share = |p: &Value| p["share_pct"].as_f64();
        // The pool that carries the work first; the lowest one in use only when it is another and lower.
        let Some(main) = [&s["claude"], &s["shared"]].into_iter().find(|p| share(p).is_some()) else { return ("not read".into(), format!("{NO_AI_ACCOUNT}{held}"), true) };
        let (left, name) = (share(main).unwrap_or(0.0), str_of(main, "name"));
        let low = share(&s["lowest"]).filter(|low| *low < left && str_of(&s["lowest"], "name") != name);
        let of = format!("of {}", plan_name(name));
        let also = low.map_or_else(|| of.clone(), |low| format!("{of}; lowest in use: {} {low:.0}%", plan_name(str_of(&s["lowest"], "name"))));
        let also = match n(&s["spent"]) { 0 => also, empty => format!("{also}; {empty} empty") };
        (format!("{left:.0}%"), format!("{also}{held}"), low.unwrap_or(left) < POOL_LOW_PCT)
    }));
    out + &crate::look_home::status_tiles(&tiles)
}

/// The agents that are not working, each in one count, the rest of the total last: beside the number that work, on both of Home's tiles.
fn agents_words(s: &Value) -> String {
    let other = |word: &str| n(&s["other"][word]);
    let ans = n(&s["resting_answering"]);
    let paused = n(&s["resting"]).saturating_sub(ans) + other("at rest");
    let mut said = format!("{} idle, {paused} at rest, ", n(&s["listening"]));
    if ans > 0 { said += &format!("{ans} at rest for pace, "); }
    if n(&s["cut_off"]) > 0 { said += &format!("{} cut off, ", n(&s["cut_off"])); }
    said += &format!("{} down, {} not read", n(&s["down"]) + other("down"), n(&s["not_read"]));
    for (word, count) in s["other"].as_object().into_iter().flatten().filter(|(word, _)| !["at rest", "down"].contains(&word.as_str())) {
        said += &format!(", {} {}", n(count), crate::render::esc(word));
    }
    said
}

/// Why the count of landings is a floor; a reader who is not signed in gets no reason, and still the floor.
fn stopped_words(lands: &Value) -> Option<&str> {
    (lands["partial"] == true).then(|| lands["stopped"].as_str().unwrap_or("not every landing could be counted"))
}

/// A pool's name as a person says it: "codex pool" is Codex.
fn plan_name(pool: &str) -> String {
    let short = crate::capacity_page::short_pool_name(pool);
    let name = short.strip_suffix(" pool").unwrap_or(&short);
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

fn mood_line(mood: &Value) -> String {
    if mood["state"] != "ok" { return "<p class=\"moods\"><a href=\"/seats\">Moods</a> <small>not read</small></p>".to_owned(); }
    let said: u64 = fleetd_seats::mood::LEVELS.iter().map(|(level, _, _)| n(&mood["counts"][level.to_string()])).sum();
    let here = n(&mood["here"]).max(said);
    let unread = n(&mood["unread"]);
    let tail = if unread > 0 { format!(" ({unread} did not read)") } else { String::new() };
    format!("<p class=\"moods\"><a href=\"/seats\">{}</a> <small>Moods that {said} of {here} agent{} last reported.{tail}</small></p>", mood_counts(&mood["counts"]), plural(here as usize))
}

fn listed(v: &Value) -> Vec<&str> { v.as_array().into_iter().flatten().filter_map(Value::as_str).collect() }

/// The free cores of the machines that are up, or that nobody read them: a missing number is never 0.
pub(crate) fn free_cores_words(nodes: &Value) -> String {
    let (read, up) = (n(&nodes["cores_read"]), n(&nodes["up"]));
    // A saved reading holds the sum alone.
    if let (None, Some(free)) = (nodes["cores_read"].as_u64(), nodes["free_cores"].as_f64()) { return format!("{free:.0} cores free to hand out"); }
    let free = nodes["free_cores"].as_f64().unwrap_or(0.0);
    match read {
        0 if up > 0 => "free cores not read".to_owned(),
        r if r < up => format!("{free:.0} cores free to hand out on the {r} read"),
        _ => format!("{free:.0} cores free to hand out"),
    }
}

/// The asks tile: of the record, how many are open, or how many nobody has taken; else of the labelled rows, those that are
/// late. How many wait for him is on the tab the tile links to: On You's cards are what he can act on.
fn asked_words(a: &Value) -> (String, String, bool) {
    if a["record"] == true {
        let (nobody, open) = (n(&a["nobody"]), format!("{} open", n(&a["open"])));
        return if nobody == 0 { (open, String::new(), false) } else { (format!("{nobody} nobody has taken"), format!("of {open}"), true) };
    }
    (format!("{} late", n(&a["late"])), format!("of {} open", n(&a["open"])), n(&a["late"]) > 0)
}

/// What waits for him, first on the page: how many, the first of them and its date; then how many of his own asks are late.
fn on_you_line(on_you: &Value, settings: &ConsoleSettings, now: f64, asked: &Value, wrong: bool) -> String {
    let late = n(&asked["late"]);
    let mut late = if late == 0 { String::new() } else { format!(" <a href=\"/on-you?tab=asked\">{late} late</a> of what you asked for.") };
    // A part taken from an earlier reading says when that was.
    if let Some(at) = [&on_you["at"], &asked["at"]].into_iter().filter(|at| at.is_number()).min_by(|a, b| a.as_f64().unwrap_or(0.0).total_cmp(&b.as_f64().unwrap_or(0.0))) {
        if let Some(age) = read_age(at, now).strip_prefix("; ") { late.push_str(&format!(" The tasks behind this were {age}.")); }
    }
    let link = |words: &str| format!("<a href=\"/on-you\">{}</a>", esc(words));
    if on_you["state"] != "ok" {
        return crate::look_home::headline("needs-you", "On You was not read.", &format!("Something may be waiting for you. {}{late}", link("Open On You")), true);
    }
    let waiting = n(&on_you["decisions"]).saturating_add(n(&on_you["asks"])).saturating_add(n(&on_you["panes"]));
    if waiting == 0 && on_you["panes_unread"] == true {
        return crate::look_home::headline("needs-you", "The agents' windows were not read.", &format!("A question may wait there. {}{late}", link("Open On You")), true);
    }
    if waiting == 0 {
        let vague = n(&on_you["vague_asks"]);
        let rest = if vague == 0 { String::new() } else { format!("<a href=\"/on-you?tab=unclear\">{}: {vague} ask{}</a>", crate::decisions::UNCLEAR, plural(vague as usize)) };
        let lead = if wrong { "Nothing is asked of you." } else { "Nothing needs you." };
        return crate::look_home::headline("needs-you", lead, &(rest + &late), false);
    }
    let first = &on_you["first"];
    if str_of(first, "title").is_empty() {
        let lead = if waiting == 1 { "One thing needs you.".to_owned() } else { format!("{waiting} things need you.") };
        return crate::look_home::headline("needs-you", &lead, &(link("Open On You") + &late), true);
    }
    let due = match crate::decisions::by_when(first, &crate::decisions::owner_zone(settings), now as i64) { d if d == "no date" => String::new(), d => format!(", {}", esc(&d)) };
    let lead = if waiting == 1 { "One thing needs you:".to_owned() } else { format!("{waiting} things need you. First:") };
    crate::look_home::headline("needs-you", &lead, &format!("{}{due}{}", link(&crate::look_home::clipped(str_of(first, "title"), 140)), if late.is_empty() { late } else { format!(".{late}") }), true)
}

/// What is wrong, worst first, one line for each kind; a source that did not read is wrong too, so "Working" is never
/// said over a number nobody has.
fn troubles(f: &Map<String, Value>) -> Vec<String> {
    let fact = |key: &str| f.get(key).unwrap_or(&Value::Null);
    let some = |names: &[&str]| {
        let more = names.len().saturating_sub(3);
        let tail = if more > 0 { format!(" and {more} more") } else { String::new() };
        esc(&format!("{}{tail}", names[..names.len().min(3)].join(", ")))
    };
    let mut all = Vec::new();
    let down: Vec<&str> = fact("down").as_array().into_iter().flatten().filter(|r| !SEATS_RESTING.contains(&str_of(r, "state"))).map(|r| str_of(r, "seat")).collect();
    if !down.is_empty() {
        all.push(format!("<a href=\"/?tab=all\">{} agent{} down</a>: {}", down.len(), if down.len() == 1 { " is" } else { "s are" }, some(&down)));
    }
    let cut_off = listed(&fact("seats")["cut_off_seats"]);
    if !cut_off.is_empty() {
        all.push(format!("<a href=\"/seats\">{} {} cut off from {} model</a>: {}", cut_off.len(), if cut_off.len() == 1 { "agent is" } else { "agents are" }, if cut_off.len() == 1 { "its" } else { "their" }, some(&cut_off)));
    }
    let boxes = listed(&fact("nodes")["down"]);
    if !boxes.is_empty() {
        all.push(format!("<a href=\"/nodes\">{} machine{} down</a>: {}", boxes.len(), if boxes.len() == 1 { " is" } else { "s are" }, some(&boxes)));
    }
    let unread: Vec<&str> = [("health", "fleetd's health"), ("seats", "agents"), ("lands", "lands"), ("asks_late", "things you asked for"), ("work", "open work"), ("nodes", "machines"), ("supply", "supply")]
        .into_iter()
        .filter(|(key, _)| !answered(key, fact(key)))
        .map(|(_, name)| name).collect();
    if !unread.is_empty() { all.push(format!("not read: {}", esc(&unread.join(", ")))); }
    all
}

fn draw_all_tiles(data: &PageData, door: Option<&str>, signed_in: bool) -> String {
    let f = &data.facts;
    let said_twice = crate::said_twice::line(f.get("said_twice").unwrap_or(&Value::Null), signed_in);
    let mut tiles = String::new();
    tiles.push_str(&opt_tile("/on-you", "On you", &f["on_you"], |o| { let (d, a) = (n(&o["decisions"]), n(&o["asks"])); let pl = |n: u64| if n == 1 { "" } else { "s" }; let vague = match n(&o["vague_asks"]) { 0 => String::new(), v => format!("; {v} other ask{}", pl(v)) }; let p = n(&o["panes"]); let asked = match p { 0 if o["panes_unread"] == true => "; the agents' windows were not read".to_owned(), 0 => String::new(), p => format!(", {p} question{} in agents' windows", pl(p)) }; ((d + a + p).to_string(), format!("{d} decision{}, {a} thing{} to do{asked}{vague}", pl(d), pl(a)), d + a + p > 0) }));
    tiles.push_str(&opt_tile("/work", "Work", &f["work"], |w| {
        let projects: Vec<String> = w["gate_projects"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        let own = if projects.is_empty() { String::new() } else { format!(" {};", crate::work_page::own_list_words(n(&w["gate"]), &projects)) };
        (n(&w["open"]).to_string(), format!("open tasks;{own} {} being worked on{}", n(&w["doing"]), look_owed_note(w)), false)
    }));
    tiles.push_str(&opt_tile("/on-you?tab=asked", "Things you asked for", f.get("asks_late").unwrap_or(&Value::Null), asked_words));
    let chat = &f["chat"];
    tiles.push_str(&if chat["state"] == "ok" {
        let newest = chat["newest"].as_object().map_or_else(|| "no messages yet".to_owned(), |r| {
            format!("newest {}, {} ago", crate::chat::room_words(r.get("room").and_then(Value::as_str).unwrap_or("")), ago_words(r.get("age_s").and_then(Value::as_u64).unwrap_or(0)))
        });
        let mut t = tile("/chat", "Chat", &n(&chat["rooms"]).to_string(), &format!("rooms and meetings, {newest}; agents' private chats are not counted{}", read_age(&chat["at"], now_s() as f64)), false);
        if n(&chat["not_indexed"]) > 0 {
            t.push_str(&tile("/health", "Rooms not indexed", &n(&chat["not_indexed"]).to_string(), "the index is still catching up", true));
        }
        t
    } else { unread_tile("/chat", "Chat", chat) });
    let seats = &f["seats"];
    tiles.push_str(&if seats["state"] == "ok" {
        let total = n(&seats["total"]);
        let words = format!("of {total} now; {}", agents_words(seats));
        tile("/seats", "Agents at work", &format!("{} at work", n(&seats["working"])), &words, n(&seats["down"]) + n(&seats["resting"]) + n(&seats["not_read"]) > 0)
    } else { unread_tile("/seats", "Agents", seats) });
    tiles.push_str(&opt_tile("/health?tab=release", "This console", &f["release"], |r| {
        let art = str_of(r, "artifact");
        let commit: String = str_of(r, "commit").chars().take(12).collect();
        let runs = "the version this console runs";
        let named = if art.is_empty() { runs.to_owned() } else { format!("{art} — {runs}") };
        match r["minted_at"].as_f64() {
            Some(at) => (format!("made {} ago", ago_words((now_s() - at).max(0.0) as u64)), format!("{named}: {commit}"), false),
            None => (commit, named, false),
        }
    }));
    tiles.push_str(&later_tile("/projects", "Projects", &f["projects"], "no project has been recorded yet", |p| {
        // Worst first, and only the lights some project has.
        let mut said: Vec<String> = ["red", "orange", "yellow", "green"].iter().filter(|c| n(&p[**c]) > 0).map(|c| format!("{} {c}", n(&p[*c]))).collect();
        let first = if said.is_empty() { "no light".to_owned() } else { said.remove(0) };
        said.push(format!("of {} projects", n(&p["total"])));
        (first, said.join(", "), false)
    }));
    tiles.push_str(&later_tile("/landed", "Landing speed", &f["lands"], "no change has landed here yet", |l| {
        let now = now_s();
        let at = if l["at"].is_number() { &l["at"] } else { f.get("read_at").unwrap_or(&Value::Null) };
        let (since, held) = (at.as_f64().map_or(0, |at| (now - at).max(0.0) as u64), read_age(at, now));
        let newest = l["newest_age_s"].as_u64().map_or_else(|| "none".to_owned(), |a| format!("{} ago", ago_words(a.saturating_add(since))));
        match stopped_words(l) {
            Some(stopped) => (format!("{}+ lands in 24 h", n(&l["day"])), format!("{stopped}{held}"), true),
            None => (format!("{} lands in 24 h", n(&l["day"])), format!("over {} repos' land ledgers; newest {newest}{held}", n(&l["repos"])), false),
        }
    }));
    tiles.push_str(&later_tile("/map", "Map", &f["map"], "no map has been made here yet", |m| {
        let unread: Vec<&str> = m["unread"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let tail = if unread.is_empty() { "no source unread".to_owned() } else { format!("not read: {}", unread.join(", ")) };
        (n(&m["regions"]).to_string(), format!("sources to search; {tail}"), !unread.is_empty())
    }));
    tiles.push_str(&opt_tile("/health", "Next restart", &f["reboot"], |r| (if r["saved"].as_bool() == Some(true) { "planned" } else { "nothing planned" }.to_owned(), r["next"].as_str().unwrap_or("").to_owned(), false)));
    tiles.push_str(&budget_tile(&f["supply"], |s| {
        let sh = s["shared"].as_object();
        let big = sh.and_then(|o| o.get("share_pct")).and_then(Value::as_f64).map_or_else(|| "not read".to_owned(), |v| format!("{v:.0}%"));
        let name = sh.and_then(|o| o.get("name")).and_then(Value::as_str).filter(|x| !x.is_empty()).unwrap_or("no pool read");
        let says = sh.and_then(|o| o.get("says")).and_then(Value::as_str).filter(|x| !x.is_empty()).map_or_else(String::new, |x| format!(": {x}"));
        let (pools, spent, unread) = (n(&s["pools"]), n(&s["spent"]), n(&s["unread"]));
        if pools == 0 { return ("none yet".into(), NO_AI_ACCOUNT.into(), false); }
        (big, format!("{name}{says}; {pools} pool{}, {spent} empty, {unread} not read", if pools == 1 { "" } else { "s" }), spent > 0 || sh.is_none())
    }));
    tiles.push_str(&opt_tile("/seats", "Fleet mood", &f["mood"], |m| {
        let low = n(&m["counts"]["1"]) + n(&m["counts"]["2"]);
        let unread = n(&m["unread"]);
        let unread_s = if unread > 0 { format!(", {unread} did not read") } else { String::new() };
        (mood_counts(&m["counts"]), format!("of {} agents, closed and stopped test ones left out: {} stale, {} no reading{unread_s}; each agent's face and its capability dots on the Agent roster", n(&m["seats"]), n(&m["stale"]), n(&m["no_reading"])), low > 0 || unread > 0)
    }));
    tiles.push_str(&opt_tile("/settings", "Settings", &f["settings"], |s| (n(&s["not_default"]).to_string(), format!("settings changed from their default, of fleet's {}; fab's are on Settings too", n(&s["keys"])), false)));
    tiles.push_str(&later_tile("/nodes", "Nodes", &f["nodes"], "no machine has reported yet", |nd| {
        let (up, tot, held) = (n(&nd["up"]), n(&nd["total"]), listed(&nd["held"]).len());
        let held = if held > 0 { format!("{held} in maintenance, ") } else { String::new() };
        let queued = crate::pages_b2::queue_count_words(&nd["queue"]);
        (format!("{up} of {tot}"), format!("{held}{}, {queued}", free_cores_words(nd)), !listed(&nd["down"]).is_empty())
    }));

    let mut cards = String::new();
    if let Some(down) = f.get("down").and_then(Value::as_array) {
        if !down.is_empty() {
            let resting = down.iter().filter(|r| SEATS_RESTING.contains(&str_of(r, "state"))).count();
            let each: String = down.iter().map(|r| {
                let (seat, state) = (str_of(r, "seat"), str_of(r, "state"));
                let tone = if SEATS_RESTING.contains(&state) { "" } else { "bad" };
                let act = door.filter(|_| !seat.is_empty()).map_or_else(String::new, |_| {
                    let href = format!("/seats?seat={}", crate::pages_b2::qenc(seat));
                    format!(r#"<p><a class="button" href="{}">Resume</a> <a class="button" href="{}">Archive</a></p>"#, esc(&href), esc(&format!("{href}&action=archive#act")))
                });
                format!(r#"<div class="node"><h3>{} <span class="pill {tone}">{}</span></h3><p class="sub">{}</p>{act}</div>"#,
                    esc(seat), esc(crate::pages_people_trace::state_shown(state, r)), esc(&crate::seat_rest::stopped(str_of(r, "reason")).unwrap_or_else(|| str_of(r, "reason").to_string()).chars().take(240).collect::<String>()))
            }).collect();
            let gone = down.len() - resting;
            let rest = if resting > 0 { format!("; {resting} at rest beside them") } else { String::new() };
            let ans = n(&f["seats"]["resting_answering"]);
            let pace_note = if ans > 0 { format!(" ({ans} more at rest for pace still answer)") } else { String::new() };
            let (head, says) = if gone == 0 {
                ("Agents at rest", format!("{resting} that {} nothing until their rest ends{pace_note}", if resting == 1 { "answers" } else { "answer" }))
            } else {
                ("Agents down", format!("{gone} whose program ended and nobody stopped{rest}"))
            };
            cards.push_str(&format!(r#"<h2>{head} <small>{says}; each opens its page</small></h2><div class="nodes">{each}</div>"#));
            if door.is_none() {
                cards.push_str(&format!(r#"<p class="notice">{}</p>"#, crate::pages_b2::READS_ONLY));
            }
        }
    }
    if let Some(unknown) = f.get("not_read").and_then(Value::as_array).filter(|u| !u.is_empty()) {
        let items: String = unknown.iter().map(|r| format!(r#"<li><b>{}</b> <span class="sub">{}</span></li>"#,
            esc(str_of(r, "seat")), esc(&str_of(r, "reason").chars().take(240).collect::<String>()))).collect();
        cards.push_str(&format!(r#"<details><summary>{} agent{} not read <small>their state could not be told, so they are not listed as down; <a href="/seats?state=Unknown">on Agents</a></small></summary><ul>{items}</ul></details>"#,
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
    let age = read_age(f.get("read_at").unwrap_or(&Value::Null), now_s());
    let age = age.strip_prefix("; ").map_or_else(String::new, |a| format!(r#"<p class="sub">Numbers {a}.</p>"#));
    format!(r#"{map_form}{age}{said_twice}<div class="home-grid-tools" data-home-tools hidden><button type="button" data-customize aria-pressed="false" aria-controls="home-tiles">Customize tiles</button><details><summary>Hidden tiles (<span data-hidden-count>0</span>)</summary><div data-hidden-tiles></div></details><button type="button" data-reset-tiles>Reset layout</button><span role="status" aria-live="polite">Drag a Move handle, or use its arrow keys. Saved in this browser only.</span></div><div class="tiles" id="home-tiles" data-home-grid>{tiles}</div>{notes_html}{cards}"#)
}

#[cfg(test)]
mod ledger_tests {
    use super::*;

    /// A held number older than a minute says its age; a fresh one does not.
    #[test]
    fn a_held_number_older_than_a_minute_says_its_age() {
        let now = 1_797_933_000.0;
        let Value::Object(mut f) = json!({
            "read_at": now - 15.0 * 60.0, "on_you": {"state": "ok", "decisions": 0, "asks": 0, "vague_asks": 0},
            "seats": {"state": "ok", "working": 2, "down": 0, "not_read": 0}, "work": {"state": "ok", "open": 3, "doing": 1},
            "nodes": {"state": "ok", "up": 1, "cores_read": 1, "free_cores": 12.0, "held": [], "down": [], "at": now - 32.0 * 60.0},
        }) else { unreachable!() };
        let html = draw_now(&f, &ConsoleSettings::default(), now);
        assert!(html.contains("1 being worked on; read 15m ago"), "{html}");
        f["work"] = json!({"state": "ok", "open": 3, "doing": 1, "ends_look_owed": 4, "ends_look_owed_oldest_age_s": 7200, "ends_waiting_for_event": 9});
        assert!(draw_now(&f, &ConsoleSettings::default(), now).contains("4 done, not yet checked by a second agent (oldest 2h); 9 wait for an event"));
        assert!(draw_going(&f, &ConsoleSettings::default(), &[], now).contains("4 done, not yet checked by a second agent (oldest 2h); 9 wait for an event"));
        f["work"] = json!({"state": "ok", "open": 3, "doing": 1, "ends_look_owed": 0, "ends_waiting_for_event": 9});
        let ev_only = draw_going(&f, &ConsoleSettings::default(), &[], now);
        assert!(ev_only.contains("9 wait for an event") && !ev_only.contains("second agent"), "{ev_only}");
        f["work"] = json!({"state": "ok", "open": 3, "doing": 1});
        assert!(html.contains("12 cores free to hand out; read 32m ago"), "the snapshot's own age: {html}");
        // Home counts landings from the held reading of the log, so an old one says its age.
        f.insert("lands".into(), json!({"state": "ok", "hour": 2, "day": 9, "at": now - 7.0 * 60.0}));
        assert!(draw_going(&f, &ConsoleSettings::default(), &[], now).contains("2 in the last hour; read 7m ago"));
        // All tiles' Lane speed tile must age newest_age_s from l["at"] too, not print a land newer than its own read.
        let live_now = now_s();
        let Value::Object(all_f) = json!({
            "on_you": {}, "work": {}, "chat": {}, "seats": {}, "release": {}, "projects": {},
            "lands": {"state": "ok", "hour": 0, "day": 9, "repos": 2, "at": live_now - 7.0 * 60.0, "newest_age_s": 180},
            "map": {}, "reboot": {}, "supply": {}, "mood": {}, "settings": {}, "nodes": {}
        }) else { unreachable!() };
        let all_html = draw_all_tiles(&PageData::ready(Vec::new(), all_f), None, true);
        assert!(all_html.contains("newest 10m ago; read 7m ago"), "Lane speed tile must add time since l[at]: {all_html}");
        f.remove("lands");
        f.insert("read_at".into(), json!(now - 5.0));
        f["nodes"]["at"] = json!(now - 5.0);
        let said = |f: &Map<String, Value>| [draw_now(f, &ConsoleSettings::default(), now), draw_going(f, &ConsoleSettings::default(), &[], now)];
        assert!(said(&f).iter().all(|h| !h.contains("Main is red") && !h.contains("main is red is not known")));
        assert!(!draw_now(&f, &ConsoleSettings::default(), now).contains("; read "), "a fresh number says nothing");
        f.insert("main".into(), json!({"state": "red", "since": now - 600.0, "tests": 3, "check": false}));
        assert!(said(&f).iter().all(|h| !h.contains("Main is red")), "a red of ten minutes is the landing's own affair");
        f.insert("main".into(), json!({"state": "red", "since": now - 4000.0, "tests": 3, "check": false}));
        for html in said(&f) { assert!(html.contains("Main is red since <time") && html.contains("</time>: 3 tests fail."), "{html}"); }
    }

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

    #[test]
    fn read_home_reuses_held_seats_cache_and_skips_fresh_walk() {
        use crate::backing::ReadLimits;
        use crate::cache::PageCache;
        use crate::seat_walk::{SeatWalk, WalkResult};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        struct CountingWalk(AtomicUsize);
        impl SeatWalk for CountingWalk {
            fn states(&self, records: &[(String, Map<String, Value>)]) -> Vec<(String, String)> {
                records.iter().map(|_| ("Working".into(), "live in fixture".into())).collect()
            }
            fn walk(&self, records: &[(String, Map<String, Value>)]) -> WalkResult {
                self.0.fetch_add(1, Ordering::SeqCst);
                WalkResult { states: self.states(records), panes: None, census: None, waiters: None, culture: None }
            }
        }

        let uniq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-home-held-seats-{}-{uniq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(
            root.join("seats/alpha-neon.json"),
            json!({"seat": "alpha-neon", "family": "gemini", "harness": "agy"}).to_string(),
        )
        .unwrap();

        let settings = ConsoleSettings::default();
        let store = BackingStore::new(root.clone(), ReadLimits::from_settings(&settings));
        let cache = Arc::new(PageCache::from_settings(&settings));
        let live = LiveSources::default();
        let walk = CountingWalk(AtomicUsize::new(0));

        // 1. Cold read_home walks once and populates the "seats" cache key via held_seats.
        let front = || PageData::ready(Vec::new(), Map::new());
        let cold = read_home(&store, &settings, None, None, Some(&walk), None, None, None, None, &live, &cache, None, front());
        assert_eq!(cold.facts["seats"]["state"], "ok");
        assert_eq!(cold.facts["seats"]["up"], 1);
        assert_eq!(walk.0.load(Ordering::SeqCst), 1, "cold read_home should walk seats once");
        assert!(cache.get("seats", settings.seats_ttl_s).is_some(), "cold read_home should populate the held seats cache");

        // 2. Second read_home (e.g. stale-home refill inside console.seats_ttl_s) reuses held_seats with 0 walks.
        let warm = read_home(&store, &settings, None, None, Some(&walk), None, None, None, None, &live, &cache, None, front());
        assert_eq!(warm.facts["seats"]["state"], "ok");
        assert_eq!(warm.facts["seats"]["up"], 1);
        assert_eq!(walk.0.load(Ordering::SeqCst), 1, "warm read_home inside seats_ttl_s must reuse held_seats and not re-walk");

        // 3. Pre-warmed held_seats entry from another page is served by read_home with 0 walks.
        let prewarmed_cache = Arc::new(PageCache::from_settings(&settings));
        let prewarmed_walk = CountingWalk(AtomicUsize::new(0));
        let seeded = crate::http::held_seats(&prewarmed_cache, &settings, &store, Some(&prewarmed_walk), None, None, None);
        assert_eq!(seeded.state, "ok");
        assert_eq!(prewarmed_walk.0.load(Ordering::SeqCst), 1);

        let from_held = read_home(
            &store, &settings, None, None, Some(&prewarmed_walk), None, None, None, None, &live, &prewarmed_cache, None, front(),
        );
        assert_eq!(from_held.facts["seats"]["up"], 1);
        assert_eq!(
            prewarmed_walk.0.load(Ordering::SeqCst),
            1,
            "read_home must hit an already-warm held_seats entry without walking again"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
