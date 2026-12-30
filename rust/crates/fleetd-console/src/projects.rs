
use crate::backing::{read_json_document, BackingStore, PageData};
use crate::home_work::{TaskHealth, TaskRows};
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

fn light_value(entry: Option<&Map<String, Value>>) -> Value {
    let said = entry.and_then(|e| e.get("state")).and_then(Value::as_object);
    let authored = said.and_then(|s| s.get("colour")).and_then(Value::as_str).filter(|c| LIGHTS.contains(c));
    let colour = authored.unwrap_or("");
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

/// Which projects are retired, which rest on the shelf and who leads each: the one read that Home, Projects, the voice
/// and the lead words take, over the authored layer and the seats under the console's own state root.
pub(crate) struct Standing {
    pub authored: Option<Map<String, Value>>,
    pub policy: fleetd_seats::team::Policy,
    named: Option<BTreeSet<String>>,
}

impl Standing {
    pub(crate) fn of(authored: Option<Map<String, Value>>, state_root: &Path, global: &Path) -> Self {
        let policy = fleetd_seats::team::home_policy(global).unwrap_or_else(|_| fleetd_seats::team::Policy {
            share_min: 0, share_max: 100, roles: ["lead", "builder", "reviewer", "checker"].iter().map(|r| (*r).to_owned()).collect(),
        });
        Self { authored, policy, named: fleetd_seats::record::seat_projects_at(state_root, global) }
    }

    fn read(store: &BackingStore, global: &Path) -> Self {
        let doc = read_json_document(&fleetd_seats::team::authored_path(global), store.limits().max_json_document_bytes);
        Self::of(doc.ok().and_then(|(v, _)| v.as_object().cloned()), store.root(), global)
    }

    /// The authored lead; Err when the team does not read.
    pub(crate) fn lead(&self, key: &str, path: &str) -> Result<Option<String>, String> {
        let Some(doc) = &self.authored else { return Ok(None) };
        fleetd_seats::team::team_in(doc, key, path, &self.policy).map(|team| team.and_then(|t| t.lead()))
    }

    /// The project is on the shelf (`team::shelved`); a team that does not read keeps it open.
    pub(crate) fn shelved(&self, key: &str, path: &str) -> bool {
        fleetd_seats::team::shelved(!matches!(self.lead(key, path), Ok(None)), key, &self.named)
    }

    fn entry(&self, key: &str, path: &str) -> Option<&Map<String, Value>> {
        authored_for(self.authored.as_ref()?.get("projects")?.as_object()?, key, path)
    }

    /// Retired: the row's own word where it has one, else the authored entry's.
    fn retired(&self, row: Option<&Value>, key: &str, path: &str) -> bool {
        row.or_else(|| self.entry(key, path).and_then(|e| e.get("retired"))).is_some_and(fleetd_infra::json::truthy)
    }
}

/// Home's Projects tile counts (each light's colour above zero, `green`, `active`, `total`) over the registry document, applying the same `registry-authored.json` overlay for `light` and `retired` that `/projects` uses without running per-card worktree, land, claims, or task scans.
pub(crate) fn home_counts(store: &BackingStore, doc: &Value) -> Value {
    let rows = doc
        .get("rows")
        .and_then(Value::as_array)
        .or_else(|| doc.get("projects").and_then(Value::as_array))
        .map_or(&[][..], Vec::as_slice);
    let stand = Standing::read(store, &store.global_dir());
    let (mut lights, mut total) = (std::collections::BTreeMap::<&str, usize>::new(), 0usize);
    for r in rows {
        let key = [str_of(r, "project"), str_of(r, "name")]
            .into_iter()
            .find(|k| !k.is_empty())
            .unwrap_or("");
        let path = str_of(r, "path");
        let entry = stand.entry(key, path);
        if stand.retired(r.get("retired"), key, path) || stand.shelved(key, path) {
            continue;
        }
        total += 1;
        let colour = if r.get("light").is_some_and(|v| !v.is_null()) {
            crate::pages_ops_supply::proj_light(r).0
        } else {
            entry
                .and_then(|e| e.get("state"))
                .and_then(Value::as_object)
                .and_then(|s| s.get("colour"))
                .and_then(Value::as_str)
                .filter(|c| LIGHTS.contains(c))
                .unwrap_or_else(|| crate::pages_ops_supply::proj_light(r).0)
        };
        if LIGHTS.contains(&colour) {
            *lights.entry(colour).or_default() += 1;
        }
    }
    let mut out = json!({"state": "ok", "green": 0, "active": total, "total": total});
    for (colour, n) in lights {
        out[colour] = json!(n);
    }
    out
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
    let raw = fleetd_infra::settings_keyed::resolve_delta(&[], &raw)
        .map(|words| Value::Array(words.into_iter().map(Value::String).collect()))
        .unwrap_or(raw);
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
    /// What is under way in each project, by title: what is being built before what is in review, the newest first.
    doing: BTreeMap<String, Vec<Value>>,
    notes: Vec<String>,
}

/// How many titles of the work under way a project's row carries.
const DOING: usize = 3;

fn open_work(tasks: Option<&TaskRows>, live: &LiveSources) -> Option<Work> {
    let read: Result<(Vec<Value>, Vec<String>), String> = if tasks.is_some() {
        crate::home_work::task_rows(tasks).map(|rows| (rows, Vec::new()))
    } else {
        let op = live.op.as_ref()?;
        crate::live::tasks(op)
    };
    Some(match read {
        Err(why) => Work { state: json!({"state": "refused", "why": why}), counts: BTreeMap::new(), doing: BTreeMap::new(), notes: Vec::new() },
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
            let mut under: Vec<&Value> = rows.iter().filter(|r| matches!(str_of(r, "stage"), "building" | "review")).collect();
            under.sort_by(|a, b| str_of(a, "stage").cmp(str_of(b, "stage")).then(b["updated_at"].as_f64().unwrap_or(0.0).total_cmp(&a["updated_at"].as_f64().unwrap_or(0.0))));
            let mut doing: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for r in under {
                let named = doing.entry(str_of(r, "project").to_owned()).or_default();
                if named.len() < DOING { named.push(json!({"id": str_of(r, "id"), "title": str_of(r, "title")})); }
            }
            Work { state: json!({"state": "ok", "why": Value::Null}), counts, doing, notes }
        }
    })
}

/// Newest landing unix timestamp per repo/project name, as `/projects` reads it.
pub fn newest_land_by_repo(state_root: &Path, global: &Path) -> BTreeMap<String, i64> {
    let store = BackingStore::new(state_root, crate::ReadLimits::from_settings(&ConsoleSettings::default())).with_global_root(global);
    crate::estate_readers::newest_land_by_repo(&store).unwrap_or_default()
}

/// The Projects page data: the registry read enriched in place. A row that already carries a card field keeps it.
pub(crate) fn read(
    store: &BackingStore, _settings: &ConsoleSettings, tasks: Option<&TaskRows>, task_health: Option<&TaskHealth>, live: &LiveSources,
    page: &Page, query: &Map<String, Value>,
) -> PageData {
    let mut base = store.read_page(page, query);
    if base.state != "ok" {
        return base;
    }
    let global = store.global_dir();
    let limit = store.limits().max_json_document_bytes;
    let now = now_s();

    let stand = Standing::read(store, &global);

    let work = open_work(tasks, live);
    let age = task_health.and_then(|th| th().ok());
    let age_rows: Vec<(String, String, (u64, u64, u64))> = age.as_ref().map_or_else(Vec::new, |snap| {
        snap.by_project.iter().map(|(name, fig)| (name.clone(), fleetd_tasks::health::known(&global, name), fig.old_tasks())).collect()
    });
    // A project can hold tasks under several names the registry folds to it (a retired name's
    // successor, a checkout basename): its count is every matching tag's rows summed — the page
    // total's own sum — never the first match's part.
    let age_for = |key: &str| -> Option<(u64, u64, u64)> {
        let ck = fleetd_tasks::health::known(&global, key);
        let mut sum = None;
        for (n, c, t) in &age_rows {
            if n.as_str() == key || c == &ck || n.as_str() == ck.as_str() {
                let s = sum.get_or_insert((0u64, 0u64, 0u64));
                s.0 += t.0;
                s.1 += t.1;
                s.2 += t.2;
            }
        }
        sum
    };
    // The canonical names of the projects this page itself calls working (not retired, not shelved);
    // the page-level count sums only those, so parked projects' old rows stay out of it.
    let mut working: BTreeSet<String> = BTreeSet::new();
    // No record at all means nothing has landed yet, not a read that failed.
    let lands = crate::estate_readers::newest_land_by_repo(store).or_else(|why| if why == crate::backing::ReadError::NotFound.to_string() { Ok(BTreeMap::new()) } else { Err(why) });
    let mut settings_map = read_json_document(&store.global_path("settings.json"), limit)
        .ok()
        .and_then(|(v, _)| v.as_object().cloned())
        .unwrap_or_default();
    fleetd_infra::settings_keyed::merge_shipped(&mut settings_map, fleetd_infra::settings_read::shipped_fleet_json());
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
        let entry = stand.entry(&key, &path);
        if !row.contains_key("light") {
            row.insert("light".into(), light_value(entry));
        }
        let retired = stand.retired(row.get("retired"), &key, &path);
        if retired && !row.contains_key("retired") {
            row.insert("retired".into(), json!(true));
        }
        let shelved = stand.shelved(&key, &path);
        row.insert("shelf".into(), json!(shelved));
        if !retired && !shelved {
            working.insert(fleetd_tasks::health::known(&global, &key));
        }
        if !row.contains_key("old_tasks") {
            if let Some((open, undated, week_ago)) = age_for(&key) {
                row.insert("old_tasks".into(), json!({"open": open, "undated": undated, "week_ago": week_ago}));
            }
        }
        if !row.contains_key("team") {
            row.insert("team".into(), team_value(stand.authored.as_ref(), &key, &path, &stand.policy));
        }
        if !row.contains_key("work") {
            if let Some(c) = work.as_ref().and_then(|w| w.counts.get(key.as_str())) {
                row.insert("work".into(), Value::Object(c.iter().map(|(k, n)| (k.clone(), json!(n))).collect()));
            }
        }
        if let Some(doing) = work.as_ref().and_then(|w| w.doing.get(key.as_str())).filter(|_| !row.contains_key("doing")) {
            row.insert("doing".into(), json!(doing));
        }
        // What its lead says of it (`fleet projects say`), as it stands in the authored entry.
        if let Some(said) = entry.and_then(|e| e.get("said")).filter(|said| said.is_object() && !row.contains_key("said")) {
            row.insert("said".into(), said.clone());
        }
        if !row.contains_key("lanes") {
            // The rooms the Lanes page lists, so both say one number.
            let (count, why) = crate::estate_readers::lane_worktrees_status(store, &path);
            if let (Some(rooms), _) = crate::estate_readers::read_project_lanes(&path, count, why, &claims) {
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
    }
    // The page's own number: the same counts summed over the projects the page calls working.
    // Health read or not decides whether the field stands at all; a read with nothing old still
    // writes its zeros, so the line never confuses "no count" with "none old".
    let old_totals = age.as_ref().map(|_| {
        let (mut open, mut undated, mut week_ago) = (0u64, 0u64, 0u64);
        for (_, ck, counts) in &age_rows {
            if working.contains(ck) {
                open += counts.0;
                undated += counts.1;
                week_ago += counts.2;
            }
        }
        (open, undated, week_ago)
    });
    if let Some(root) = base.facts.get_mut("document").and_then(Value::as_object_mut) {
        root.insert(rows_key.into(), Value::Array(rows));
        if let Some((open, undated, week_ago)) = old_totals {
            root.insert("old_tasks".into(), json!({"open": open, "undated": undated, "week_ago": week_ago}));
        }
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
        if lands.as_ref().is_err_and(|why| why != crate::engine_lands::STILL_READING) {
            root.insert("lands_failed".into(), json!(true));
        }
        if !ships.is_empty() || settings_map.contains_key("ship.mode_by_project") {
            root.insert("ship".into(), json!({"state": "ok", "modes": Value::Object(ships)}));
        }
        root.insert("read_at".into(), json!(now));
    }
    base
}

#[cfg(test)]
mod delta_tests {
    use super::*;

    #[test]
    fn ship_modes_resolves_words_delta_override() {
        let mut settings = Map::new();
        settings.insert(
            "ship.mode_by_project".into(),
            json!({"add": ["alpha=gate", "beta=auto"], "drop": ["beta=auto"]}),
        );
        let modes = ship_modes(&settings, 1_800_000_000.0);
        assert!(modes.contains_key("alpha"), "delta-added project must resolve: {modes:?}");
        assert!(!modes.contains_key("beta"), "delta-dropped project must be omitted: {modes:?}");
        assert!(!modes.contains_key("add") && !modes.contains_key("drop"), "delta keys must not be treated as projects: {modes:?}");
    }
}
