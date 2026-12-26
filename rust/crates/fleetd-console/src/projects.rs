
use crate::backing::{read_json_document, BackingStore, PageData};
use crate::home_work::TaskRows;
use crate::live::LiveSources;
use crate::registry::Page;
use crate::settings::ConsoleSettings;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

const LIGHTS: &[&str] = &["red", "orange", "yellow", "green"];

use fleetd_infra::time::now_epoch as now_s;

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn same_location(one: &str, other: &str) -> bool {
    if one.trim_end_matches('/') == other.trim_end_matches('/') {
        return true;
    }
    let canon = |p: &str| Path::new(p).is_absolute().then(|| fs::canonicalize(p).ok()).flatten();
    matches!((canon(one), canon(other)), (Some(a), Some(b)) if a == b)
}

fn authored_for<'a>(projects: &'a Map<String, Value>, key: &str, path: &str) -> Option<&'a Map<String, Value>> {
    let matches = |e: &'a Map<String, Value>| match e.get("path").and_then(Value::as_str) {
        None => true,
        Some(p) => path.is_empty() || same_location(p, path),
    };
    if let Some(e) = projects.get(key).and_then(Value::as_object).filter(|e| matches(e)) {
        return Some(e);
    }
    if path.is_empty() {
        return None;
    }
    let stamped = format!("{key}/{}", &fleetd_infra::crypto::sha1_hex(path.as_bytes())[..8]);
    projects.get(&stamped).and_then(Value::as_object).filter(|e| {
        e.get("path").and_then(Value::as_str).is_some_and(|p| same_location(p, path))
    })
}

fn team_value(doc: Option<&Map<String, Value>>, key: &str, path: &str, policy: &fleetd_seats::team::Policy) -> Value {
    let Some(doc) = doc else { return json!({"problem": "authored team absent"}) };
    match fleetd_seats::team::team_in(doc, key, path, policy) {
        Ok(Some(t)) => json!({
            "project": key, "authored": true, "v": t.v,
            "by": t.said.get("by").cloned().unwrap_or(Value::Null),
            "ts": t.said.get("ts").cloned().unwrap_or(Value::Null),
            "reason": t.said.get("reason").cloned().unwrap_or(Value::Null),
            "members": t.members, "shares": Value::Object(t.shares), "problem": Value::Null,
        }),
        Ok(None) => json!({"problem": "authored team absent"}),
        Err(why) => json!({"problem": why}),
    }
}

fn light_value(row: &Value, entry: Option<&Map<String, Value>>) -> Value {
    let said = entry.and_then(|e| e.get("state")).and_then(Value::as_object);
    let authored = said.and_then(|s| s.get("colour")).and_then(Value::as_str).filter(|c| LIGHTS.contains(c));
    let colour = authored.or_else(|| row.get("status").and_then(Value::as_str)).unwrap_or("dormant");
    let text = |k: &str| said.and_then(|s| s.get(k)).and_then(Value::as_str).unwrap_or("").to_owned();
    json!({
        "colour": colour, "authored": authored.is_some(),
        "reason": text("reason"), "by": text("by"),
        "ts": said.and_then(|s| s.get("ts")).cloned().unwrap_or(Value::Null),
    })
}

/// The authored lead of each of these projects (team::lead), with the two files read once for all of them: read
/// once for each of 22 projects, they were half of a signed-in draw of Chat.
pub(crate) fn leads(global: &Path, projects: &BTreeSet<&str>) -> BTreeSet<String> {
    let doc = |path: &Path| read_json_document(path, 8 << 20).ok().map(|(v, _)| v);
    let read = || Some((
        fleetd_seats::team::home_policy(global).ok()?,
        doc(&fleetd_infra::fs::shared_target(&global.join("registry.json")).ok()?)?,
        doc(&fleetd_seats::team::authored_path(global))?,
    ));
    let Some((policy, registry, authored)) = read() else { return BTreeSet::new() };
    let Some(authored) = authored.as_object() else { return BTreeSet::new() };
    projects.iter().filter_map(|key| {
        let at = registry["projects"].get(*key)?["path"].as_str().unwrap_or("");
        fleetd_seats::team::team_in(authored, key, at, &policy).ok()??.lead()
    }).collect()
}

/// Home's Projects tile counts (`green`, `active`, `total`) over the registry document, applying the same
/// `registry-authored.json` overlay for `light` and `retired` that `/projects` uses without running per-card
/// worktree, land, claims, or task scans.
pub(crate) fn home_counts(store: &BackingStore, doc: &Value) -> Value {
    let rows = doc
        .get("rows")
        .and_then(Value::as_array)
        .or_else(|| doc.get("projects").and_then(Value::as_array))
        .map_or(&[][..], Vec::as_slice);
    let global = store.global_dir();
    let limit = store.limits().max_json_document_bytes;
    let authored_doc = read_json_document(&fleetd_seats::team::authored_path(&global), limit)
        .ok()
        .and_then(|(v, _)| v.as_object().cloned());
    let authored_projects = authored_doc
        .as_ref()
        .and_then(|d| d.get("projects"))
        .and_then(Value::as_object);
    let (mut green, mut active, mut total) = (0usize, 0usize, 0usize);
    for r in rows {
        let key = [str_of(r, "project"), str_of(r, "name")]
            .into_iter()
            .find(|k| !k.is_empty())
            .unwrap_or("");
        let path = str_of(r, "path");
        let entry = authored_projects.and_then(|p| authored_for(p, key, path));
        let retired = match r.get("retired") {
            Some(v) => fleetd_infra::json::truthy(v),
            None => entry
                .and_then(|e| e.get("retired"))
                .is_some_and(fleetd_infra::json::truthy),
        };
        if retired || str_of(r, "status") == "shelf" {
            continue;
        }
        total += 1;
        if str_of(r, "status") == "active" {
            active += 1;
        }
        let is_green = if r.get("light").is_some_and(|v| !v.is_null()) {
            crate::pages_ops_supply::proj_light(r).0 == "green"
        } else if let Some(c) = entry
            .and_then(|e| e.get("state"))
            .and_then(Value::as_object)
            .and_then(|s| s.get("colour"))
            .and_then(Value::as_str)
            .filter(|c| LIGHTS.contains(c))
        {
            c == "green"
        } else {
            crate::pages_ops_supply::proj_light(r).0 == "green"
        };
        if is_green {
            green += 1;
        }
    }
    json!({"state": "ok", "green": green, "active": active, "total": total})
}

fn ship_record(project: &str, raw: &Value, now: f64) -> Option<Value> {
    let arg = |p: &str, name: &str| -> Option<String> {
        let head = p.split_once(":because=").map_or(p, |(h, _)| h);
        let needle = format!(":{name}=");
        head.split(&needle).nth(1).map(|rest| {
            // The clause ends where the next known clause begins.
            ["expires_at=", "set_by=", "set_at="].iter()
                .filter_map(|f| rest.find(&format!(":{f}")).map(|i| (i, f)))
                .min_by_key(|(i, _)| *i)
                .map_or(rest, |(i, _)| &rest[..i])
        }).map(str::trim).filter(|s| !s.is_empty() && *s != "none").map(str::to_owned)
    };
    let (mode, effective, expires_at, set_by, because) = if let Some(obj) = raw.as_object() {
        let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("gated").to_owned();
        let exp = obj.get("expires_at").cloned().unwrap_or(Value::Null);
        let exp_iso = match &exp {
            Value::String(s) => (!s.is_empty()).then(|| s.clone()),
            Value::Number(n) => UtcTimestamp::from_unix_parts(n.as_f64()?.floor() as i64, 0).map(UtcTimestamp::format_utc_seconds),
            _ => None,
        };
        let expired = mode == "fast"
            && exp_iso.as_deref().and_then(UtcTimestamp::parse_iso_utc).is_some_and(|t| t.as_unix_f64() <= now);
        let effective = if mode == "gated" || expired { "gated".to_owned() } else { mode.clone() };
        let set_by = obj.get("set_by").or_else(|| obj.get("by")).and_then(Value::as_str).map(str::to_owned);
        let because = obj.get("because").and_then(Value::as_str).map(str::to_owned);
        (mode, effective, exp_iso, set_by, because)
    } else {
        let word = raw.as_str()?;
        let rest = word.split_once('=').map_or("", |(_, r)| r);
        let (head, because) = rest.split_once(":because=").map_or((rest, None), |(h, b)| (h, Some(b.to_owned())));
        let mode = head.split(':').next().unwrap_or("gated").to_owned();
        let expires_at = arg(head, "expires_at");
        let set_by = arg(head, "set_by");
        let expired = mode == "fast"
            && expires_at.as_deref().and_then(UtcTimestamp::parse_iso_utc).is_some_and(|t| t.as_unix_f64() <= now);
        let effective = if mode == "gated" || expired { "gated".to_owned() } else { mode.clone() };
        (mode, effective, expires_at, set_by, because)
    };
    Some(json!({
        "project": project, "mode": mode, "effective": effective, "expires_at": expires_at,
        "set_by": set_by, "because": because, "source": "override",
    }))
}

/// The `ship.mode_by_project` records by project: array of words, a JSON string of them, or the object map the owner
/// door writes.
fn ship_modes(settings: &Map<String, Value>, now: f64) -> Map<String, Value> {
    let raw = match settings.get("ship.mode_by_project") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => return Map::new(),
    };
    let mut out = Map::new();
    match raw {
        Value::Array(words) => {
            for w in words.iter().filter_map(Value::as_str) {
                let Some(project) = w.split_once('=').map(|(p, _)| p.to_owned()) else { continue };
                if let Some(rec) = ship_record(&project, &Value::String(w.to_owned()), now) {
                    out.insert(project, rec);
                }
            }
        }
        Value::Object(map) => {
            for (project, v) in map {
                if let Some(rec) = ship_record(&project, &v, now) {
                    out.insert(project, rec);
                }
            }
        }
        _ => {}
    }
    out
}

struct Work {
    state: Value,
    counts: BTreeMap<String, BTreeMap<String, u64>>,
    notes: Vec<String>,
}

fn open_work(tasks: Option<&TaskRows>, live: &LiveSources) -> Option<Work> {
    let read: Result<(Vec<Value>, Vec<String>), String> = if tasks.is_some() {
        crate::home_work::task_rows(tasks).map(|rows| (rows, Vec::new()))
    } else {
        let op = live.op.as_ref()?;
        crate::live::tasks(op)
    };
    Some(match read {
        Err(why) => Work { state: json!({"state": "refused", "why": why}), counts: BTreeMap::new(), notes: Vec::new() },
        Ok((rows, notes)) => {
            let mut counts: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
            for r in &rows {
                let project = str_of(r, "project");
                let key = if project.is_empty() { "no project" } else { project };
                let stage = str_of(r, "stage").to_owned();
                let entry = counts.entry(key.to_owned()).or_insert_with(|| {
                    ["todo", "building", "review", "landed"].into_iter().map(|k| (k.to_owned(), 0)).collect()
                });
                *entry.entry(stage).or_default() += 1;
            }
            Work { state: json!({"state": "ok", "why": Value::Null}), counts, notes }
        }
    })
}

/// The Projects page data: the registry read enriched in place. A row that already carries a card field keeps it.
pub(crate) fn read(
    store: &BackingStore, _settings: &ConsoleSettings, tasks: Option<&TaskRows>, live: &LiveSources,
    page: &Page, arg: &str, query: &Map<String, Value>,
) -> PageData {
    let mut base = store.read_page(page, arg, query);
    if base.state != "ok" {
        return base;
    }
    let global = store.global_dir();
    let limit = store.limits().max_json_document_bytes;
    let now = now_s();

    let authored_doc = read_json_document(&fleetd_seats::team::authored_path(&global), limit)
        .ok()
        .and_then(|(v, _)| v.as_object().cloned());
    let authored_projects = authored_doc.as_ref().and_then(|d| d.get("projects")).and_then(Value::as_object);
    let default_policy = fleetd_seats::team::Policy {
        share_min: 0, share_max: 100, roles: ["lead", "builder", "reviewer", "checker"].iter().map(|r| (*r).to_owned()).collect(),
    };
    let policy = fleetd_seats::team::home_policy(&global).unwrap_or(default_policy);

    let work = open_work(tasks, live);
    let lands = crate::estate_readers::newest_land_by_repo(store);
    let settings_map = read_json_document(&store.global_path("settings.json"), limit)
        .ok()
        .and_then(|(v, _)| v.as_object().cloned())
        .unwrap_or_default();
    let ships = ship_modes(&settings_map, now);

    let claims = crate::estate_readers::active_lane_claims(store, now);

    let Some(doc) = base.facts.get_mut("document").and_then(Value::as_object_mut) else { return base };
    let rows_key = if doc.get("rows").is_some_and(Value::is_array) { "rows" }
        else if doc.get("projects").is_some_and(Value::is_array) { "projects" } else { return base };
    let mut rows: Vec<Value> = doc.get(rows_key).and_then(Value::as_array).cloned().unwrap_or_default();
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        let field = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let key = [field("project"), field("name")].into_iter().find(|k| !k.is_empty()).unwrap_or_default();
        let path = row.get("path").and_then(Value::as_str).unwrap_or("").to_owned();
        let entry = authored_projects.and_then(|p| authored_for(p, &key, &path)).cloned();
        if !row.contains_key("light") {
            row.insert("light".into(), light_value(&Value::Object(row.clone()), entry.as_ref()));
        }
        if !row.contains_key("retired")
            && entry.as_ref().and_then(|e| e.get("retired")).is_some_and(fleetd_infra::json::truthy)
        {
            row.insert("retired".into(), json!(true));
        }
        if !row.contains_key("team") {
            row.insert("team".into(), team_value(authored_doc.as_ref(), &key, &path, &policy));
        }
        if !row.contains_key("work") {
            if let Some(c) = work.as_ref().and_then(|w| w.counts.get(key.as_str())) {
                row.insert("work".into(), Value::Object(c.iter().map(|(k, n)| (k.clone(), json!(n))).collect()));
            }
        }
        if !row.contains_key("lanes") {
            // The rooms the Lanes page lists, so both say one number.
            if let (Some(rooms), _) = crate::estate_readers::read_project_lanes(&path, None, None, &claims) {
                let held = rooms.iter().filter(|room| room["held"] == true).count();
                row.insert("lanes".into(), json!({"total": rooms.len(), "held": held}));
            }
        }
        if !row.contains_key("land") && !row.contains_key("land_problem") {
            match &lands {
                Ok(newest) => {
                    let repo = Path::new(&path).file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if let Some(at) = newest.get(repo).or_else(|| newest.get(key.as_str())) {
                        row.insert("land".into(), json!({"age_s": ((now as i64) - at).max(0), "repo": repo}));
                    }
                }
                Err(why) => {
                    row.insert("land_problem".into(), json!({"state": "unread", "why": why}));
                }
            }
        }
        if !row.contains_key("ship") {
            if let Some(rec) = ships.get(key.as_str()) {
                row.insert("ship".into(), rec.clone());
            }
        }
        if !row.contains_key("last_seen_age_s") {
            if let Some(seen) = row.get("last_seen").and_then(Value::as_f64) {
                row.insert("last_seen_age_s".into(), json!(((now - seen).max(0.0)) as i64));
            }
        }
    }
    if let Some(root) = base.facts.get_mut("document").and_then(Value::as_object_mut) {
        root.insert(rows_key.into(), Value::Array(rows));
        if let Some(work) = work.as_ref() {
            root.insert("work_state".into(), work.state.clone());
            root.insert("work_notes".into(), json!(work.notes));
            if let Some(unscoped) = work.counts.get("no project") {
                root.insert("unscoped_work".into(), Value::Object(unscoped.iter().map(|(k, n)| (k.clone(), json!(n))).collect()));
            }
        }
        if lands.is_ok() || !root.contains_key("lands_read") {
            root.insert("lands_read".into(), json!(lands.is_ok()));
        }
        if !ships.is_empty() || settings_map.contains_key("ship.mode_by_project") {
            root.insert("ship".into(), json!({"state": "ok", "modes": Value::Object(ships)}));
        }
        root.insert("read_at".into(), json!(now));
    }
    base
}
