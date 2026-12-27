//! Estate-layout readers for real hub directories (`<home>/.fleet/_global/`,
//! `<home>/.fleet/_global/.state/`, `<home>/.fleet/_global/fleetd-front/`, `<home>/.cache/fleet/`).
//!
//! Most readers check their legacy/fixture path first. Landed prefers pushed heads and trunk
//! records over the legacy export. All use `BackingStore`'s bounded, symlink-safe (`open_no_follow`)
//! primitives. Missing files stay `UNKNOWN` — nothing invents empty data or reads `$HOME` outside
//! the bound estate hierarchy.

use crate::backing::{
    open_read, read_bounded_text, read_cached_append_tail_bytes, read_json_dir_named,
    read_json_document, read_jsonl_tail, settled_dir_stamp, settled_file_stamp, BackingStore,
    FileStamp, PageData, ReadError, SourceReport,
};
use crate::owner_reads::{toggle_rows, TOGGLES};
use fleetd_bones::settings::NO_FAB;
use fleetd_store::settings::{val, SettingsDuty};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

fn sv<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(Value::as_str).unwrap_or("") }
fn sv2<'a>(v: &'a Value, a: &str, b: &str) -> &'a str { let s = sv(v, a); if s.is_empty() { sv(v, b) } else { s } }
fn is_closed(st: &str) -> bool { matches!(st, "done" | "closed" | "completed" | "retired" | "cancelled" | "canceled" | "dropped") }

fn unknown_doc(name: &str, path: &Path, err: &ReadError) -> PageData { PageData::unknown(SourceReport::unknown(name, path, true, err.to_string())) }
/// A fresh install has no producer output yet: the page says in plain words what is missing and what fills it,
/// never a bare "not found" (README hole 5).
/// What it says where fab was never set up.
const NO_ROOT: &str = "fab is not set up: this box has no fab root";
/// What it says where no machine has written its meter; Home's Nodes tile knows it by this.
pub(crate) const NO_MACHINES_YET: &str = "no machines yet — the utilization meter writes this once seats run";
fn missing_doc(name: &str, path: &Path, why: &str) -> PageData { PageData::unknown(SourceReport::unknown(name, path, true, why)) }
fn unknown_fact(name: &str, path: &Path, err: &ReadError, key: &str) -> PageData { let mut d = unknown_doc(name, path, err); d.facts.insert(key.into(), Value::Null); d }
fn ready_fact(name: &str, path: &Path, bytes: u64, key: &str, val: Value) -> PageData { PageData::ready(vec![SourceReport::ready(name, path, true, bytes)], Map::from_iter([(key.into(), val)])) }
fn ready_doc(name: &str, path: &Path, bytes: u64, doc: Value) -> PageData { ready_fact(name, path, bytes, "document", doc) }
fn ready_rows(name: &str, path: &Path, bytes: u64, rows: Vec<Value>) -> PageData { ready_fact(name, path, bytes, "rows", Value::Array(rows)) }
fn read_dir_vals(store: &BackingStore, dir: &Path) -> Result<(Vec<(String, Value)>, u64), ReadError> {
    let lim = store.limits();
    read_json_dir_named::<Value>(dir, lim.max_directory_records, lim.max_json_document_bytes)
}
fn opt_doc(store: &BackingStore, path: &Path) -> Result<Option<(Value, u64)>, ReadError> {
    match read_json_document(path, store.limits().max_json_document_bytes) { Ok(v) => Ok(Some(v)), Err(ReadError::NotFound) => Ok(None), Err(e) => Err(e) }
}
fn opt_jsonl(store: &BackingStore, path: &Path) -> Result<Option<(Vec<Value>, u64)>, ReadError> {
    let lim = store.limits();
    match read_jsonl_tail::<Value>(path, lim.max_log_read_bytes, lim.max_log_rows) { Ok(v) => Ok(Some(v)), Err(ReadError::NotFound) => Ok(None), Err(e) => Err(e) }
}
fn doc_or(store: &BackingStore, name: &str, primary: PathBuf, fallback: impl FnOnce(&Path) -> PageData) -> PageData {
    match opt_doc(store, &primary) { Ok(Some((doc, bytes))) => ready_doc(name, &primary, bytes, doc), Err(e) => unknown_doc(name, &primary, &e), Ok(None) => fallback(&primary) }
}
fn rows_or(store: &BackingStore, name: &str, primary: PathBuf, fallback: impl FnOnce(&Path) -> PageData) -> PageData {
    match opt_jsonl(store, &primary) { Ok(Some((rows, bytes))) => ready_rows(name, &primary, bytes, rows), Err(e) => unknown_doc(name, &primary, &e), Ok(None) => fallback(&primary) }
}

const FOLLOW_LINE_MAX: usize = 1 << 20;
const FOLLOW_ROWS_MAX: usize = 16_384;

fn opt_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> { Ok(Option::<Value>::deserialize(d)?.and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()) }

#[derive(Clone, Debug, Default, Deserialize)]
struct FollowRow {
    #[serde(default, deserialize_with = "opt_str")] id: String, #[serde(default, deserialize_with = "opt_str")] kind: String,
    #[serde(default, deserialize_with = "opt_str")] title: String, #[serde(default, deserialize_with = "opt_str")] owner: String,
    #[serde(default, deserialize_with = "opt_str")] priority: String, #[serde(default, deserialize_with = "opt_str")] project: String,
    #[serde(default, deserialize_with = "opt_str")] about: String, #[serde(default, deserialize_with = "opt_str")] state: String,
    /// A routed row's word for its state: it carries no `state`.
    #[serde(default, deserialize_with = "opt_str")] status: String,
    #[serde(default, deserialize_with = "opt_str")] next: String,
}

#[derive(Default, Debug)]
pub(crate) struct FollowCache { path: PathBuf, dev: u64, ino: u64, offset: u64, mtime: (i64, i64), rows: BTreeMap<String, FollowRow> }

fn apply_follow(map: &mut BTreeMap<String, FollowRow>, ops: Vec<(String, Option<FollowRow>)>) -> Result<(), ReadError> {
    for (id, row) in ops {
        if let Some(r) = row {
            if !map.contains_key(&id) && map.len() >= FOLLOW_ROWS_MAX { return Err(ReadError::TooLarge); }
            map.insert(id, r);
        } else { map.remove(&id); }
    }
    Ok(())
}

fn follow_latest(store: &BackingStore) -> Result<(PathBuf, Vec<FollowRow>, u64), ReadError> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let path = store.global_path("follow.jsonl");
    // When duty 8's resident task fold is bound to the console, read directly from that one warm fold instead of
    // re-streaming the ~224 MiB `follow.jsonl` file off disk. Keep symlink and missing-file semantics via lstat.
    if let Some(read_rows) = store.follow_rows() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ReadError::NotFound),
            Err(e) => return Err(ReadError::Io(e.to_string())),
        };
        if meta.file_type().is_symlink() {
            return Err(ReadError::Io("follow.jsonl is a symlink".into()));
        }
        let values = read_rows().map_err(ReadError::Io)?;
        if values.len() > FOLLOW_ROWS_MAX {
            return Err(ReadError::TooLarge);
        }
        let mut rows = Vec::with_capacity(values.len());
        for v in values {
            let mut row: FollowRow = serde_json::from_value(v).map_err(|e| ReadError::Shape(e.to_string()))?;
            if row.state.is_empty() { row.state = std::mem::take(&mut row.status); }
            if row.id.is_empty() {
                continue;
            }
            if row.kind == "goal" || row.id.starts_with("goal/") || !is_closed(&row.state) {
                rows.push(row);
            }
        }
        return Ok((path, rows, meta.len()));
    }
    // Single-flight fallback for standalone/unbound BackingStore instances: concurrent `/work`, `/big-asks`, `/plan`
    // fills serialize so only one thread reads cold `follow.jsonl` and subsequent callers hit the warm cache.
    let _fill = store.follow_fill().lock().unwrap_or_else(|p| p.into_inner());
    let mut file = match open_read(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut c = store.follow_cache().lock().unwrap_or_else(|p| p.into_inner());
            if c.path == path { *c = FollowCache::default(); }
            return Err(ReadError::NotFound);
        }
        Err(e) => return Err(ReadError::Io(e.to_string())),
    };
    let meta = file.metadata().map_err(|e| ReadError::Io(e.to_string()))?;
    let (dev, ino, len, mtime) = (meta.dev(), meta.ino(), meta.len(), (meta.mtime(), meta.mtime_nsec()));
    let seek_from = {
        let c = store.follow_cache().lock().unwrap_or_else(|p| p.into_inner());
        let same = c.path == path && c.dev == dev && c.ino == ino;
        if same && c.offset == len && c.mtime == mtime { return Ok((path, c.rows.values().cloned().collect(), len)); }
        if same && c.offset < len { c.offset } else { 0 }
    };
    if seek_from > 0 { file.seek(SeekFrom::Start(seek_from)).map_err(|e| ReadError::Io(e.to_string()))?; }
    let (mut rdr, mut buf, mut committed, mut delta, mut extra) = (BufReader::new(file), Vec::new(), seek_from, Vec::new(), Vec::new());
    loop {
        buf.clear();
        let n = (&mut rdr).take(FOLLOW_LINE_MAX as u64 + 1).read_until(b'\n', &mut buf).map_err(|e| ReadError::Io(e.to_string()))?;
        if n == 0 { break; }
        if buf.len() > FOLLOW_LINE_MAX { return Err(ReadError::TooLarge); }
        let complete = buf.ends_with(b"\n");
        if complete { committed = committed.saturating_add(n as u64); }
        if buf.iter().all(|b| b.is_ascii_whitespace()) { continue; }
        let row: FollowRow = serde_json::from_slice(&buf).map_err(|e| ReadError::Shape(e.to_string()))?;
        if row.id.is_empty() { continue; }
        let keep = row.kind == "goal" || row.id.starts_with("goal/") || !is_closed(&row.state);
        if complete { delta.push((row.id.clone(), keep.then_some(row))); } else { extra.push((row.id.clone(), keep.then_some(row))); }
    }
    let mut c = store.follow_cache().lock().unwrap_or_else(|p| p.into_inner());
    let same = c.path == path && c.dev == dev && c.ino == ino;
    let mut out = if seek_from == 0 {
        let mut next = BTreeMap::new();
        apply_follow(&mut next, delta)?;
        let snap = next.clone();
        if !(same && c.offset > committed) { *c = FollowCache { path: path.clone(), dev, ino, offset: committed, mtime, rows: next }; }
        snap
    } else {
        if same && c.offset == seek_from {
            let mut next = c.rows.clone();
            apply_follow(&mut next, delta)?;
            (c.rows, c.offset, c.mtime) = (next, committed, mtime);
        }
        c.rows.clone()
    };
    apply_follow(&mut out, extra)?;
    Ok((path, out.into_values().collect(), len))
}

/// Dispatch document-shaped pages by source name (`BackingStore::read_document_page`).
pub(crate) fn read_document_named(store: &BackingStore, name: &str, path: PathBuf) -> PageData {
    match name {
        "burndown" => read_burndown(store, path),
        "project registry" => read_projects(store, path),
        "lane registry" => read_lanes(store, path),
        "vitals" => read_drives(store, path),
        "settings fold" => read_settings(store, path),
        "node capacity" => read_nodes(store, path),
        "big asks" => read_big_asks(store, path),
        "actuators" => read_actuators(store),
        "planner read-out" => read_plan(store, path),
        "accounts" => read_quota(store, path),
        "session catalog" => read_sessions(store, path),
        "fire record" => read_fire(store, path),
        "configs" => read_configs(store, path),
        "loop state" => read_loop(store, path, ""),
        "models" => read_models(store, path),
        _ => doc_or(store, name, path, |p| unknown_doc(name, p, &ReadError::NotFound)),
    }
}

/// Dispatch JSONL-shaped pages by source name (`BackingStore::read_jsonl_page`).
pub(crate) fn read_jsonl_named(store: &BackingStore, name: &str, path: PathBuf) -> PageData {
    match name {
        "whisper fire log" => read_whispers(store, path),
        "trace index" => read_trace(store, path),
        "land ledger" => read_landed(store, path),
        _ => rows_or(store, name, path, |p| unknown_fact(name, p, &ReadError::NotFound, "rows")),
    }
}

fn read_burndown(store: &BackingStore, primary: PathBuf) -> PageData {
    match opt_doc(store, &primary) {
        Ok(Some((doc, bytes))) if ["open_now", "series", "points", "state"].iter().any(|k| doc.get(*k).is_some()) => {
            return ready_doc("burndown", &primary, bytes, doc);
        }
        Err(e) => return unknown_doc("burndown", &primary, &e),
        _ => {}
    }
    let days = store.global_path(".state/burndown/days.jsonl");
    match opt_jsonl(store, &days) {
        Ok(Some((raw, bytes))) if !raw.is_empty() => {
            // The day file's own reader: a day counted again reads once, as its later row.
            let rows: Vec<Value> = fleetd_tasks::burndown::rows(&days).into_iter().map(Value::Object).collect();
            let series: Vec<Value> = rows.iter().map(|r| {
                let t = r.get("total").unwrap_or(r);
                json!({"day": sv(r, "day"), "open": t["open"].as_u64().unwrap_or(0), "opened": t["opened"].as_u64().unwrap_or(0), "closed": t["closed"].as_u64().unwrap_or(0), "projects": r.get("projects").and_then(Value::as_object).map(|p| p.keys().cloned().collect::<Vec<_>>())})
            }).collect();
            let last = series.last().cloned().unwrap_or(Value::Null);
            let opened: u64 = series.iter().filter_map(|p| p["opened"].as_u64()).sum();
            let closed: u64 = series.iter().filter_map(|p| p["closed"].as_u64()).sum();
            let caption = format!("{} counted days through {}", series.len(), sv(&last, "day"));
            ready_doc("burndown", &days, bytes, json!({
                "state": "ok", "hours": (series.len() as u64).max(1) * 24,
                "open_now": last["open"].as_u64().unwrap_or(0), "opened": opened, "closed": closed,
                "series": series, "caption": caption,
            }))
        }
        Ok(Some(_)) => ready_doc("burndown", &days, 0, json!({"state": "empty", "hours": 72, "open_now": 0})),
        Ok(None) => missing_doc("burndown", &days, "no burndown yet — the burndown tick counts the task ledger's days once it has run"),
        Err(e) => unknown_doc("burndown", &days, &e),
    }
}

fn read_projects(store: &BackingStore, path: PathBuf) -> PageData {
    match read_json_document(&path, store.limits().max_json_document_bytes) {
        Ok((mut doc, bytes)) => {
            if doc.get("rows").is_none() {
                if let Some(map) = doc.get("projects").and_then(Value::as_object) {
                    let rows: Vec<Value> = map.iter().map(|(k, v)| {
                        let mut obj = v.as_object().cloned().unwrap_or_default();
                        obj.entry("project").or_insert_with(|| json!(k));
                        obj.entry("name").or_insert_with(|| json!(k));
                        Value::Object(obj)
                    }).collect();
                    if let Some(root) = doc.as_object_mut() { root.insert("rows".into(), Value::Array(rows)); }
                }
            }
            if doc.get("burndown").is_none() {
                if let Ok(Some((rows, _))) = opt_jsonl(store, &store.global_path(".state/burndown/days.jsonl")) {
                    if let (Some(last), Some(root)) = (rows.into_iter().last(), doc.as_object_mut()) {
                        root.insert("burndown".into(), last);
                    }
                }
            }
            ready_doc("project registry", &path, bytes, doc)
        }
        Err(e) => unknown_doc("project registry", &path, &e),
    }
}

fn lane_worktrees_status(store: &BackingStore, path: &str) -> (Option<u64>, Option<&'static str>) {
    let trimmed = path.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return (None, Some("no checkout path"));
    }
    if !Path::new(trimmed).exists() {
        return (None, Some("checkout missing"));
    }
    let git_dir = Path::new(trimmed).join(".git");
    match fs::metadata(&git_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(m) if m.is_file() => return (None, Some("linked .git file")),
        Ok(_) => return (None, Some("not a git repo")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, Some("not a git repo")),
        Err(_) => return (None, Some("git dir unread")),
    }
    let admin = git_dir.join("worktrees");
    let entries = match fs::read_dir(&admin) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Some(0), None),
        Err(_) => return (None, Some("worktrees dir unread")),
    };
    let cap = store.limits().max_directory_records;
    let mut seen = 0u64;
    for entry in entries.take(cap + 1) {
        if entry.is_err() {
            return (None, Some("worktrees dir unread"));
        }
        seen += 1;
    }
    if seen <= cap as u64 { (Some(seen), None) } else { (None, Some("worktrees dir over cap")) }
}

/// Every live grant of the custody book, the one `fab work list` reads: `{resource, holder, left_s}`. A book that is
/// absent or does not read is its why, never an empty list.
pub(crate) const NO_CLAIMS_BOOK: &str = "no claims book yet: the first claim writes it";

pub(crate) fn live_claims(store: &BackingStore, now: f64) -> Result<Vec<Value>, String> {
    // Its settings through the cached reader: Home asks this on every refill (claimsbook::path reads them afresh).
    let root = store.global_dir();
    let settings = opt_doc(store, &root.join("settings.json")).map_err(|e| format!("settings.json: {e}"))?.map(|(v, _)| v);
    let book = fleetd_infra::claimsbook::path_in(&root, settings.as_ref().and_then(Value::as_object).unwrap_or(&Map::new()))?;
    let (doc, _) = opt_doc(store, &book).map_err(|e| e.to_string())?.ok_or(NO_CLAIMS_BOOK)?;
    let grants = doc.as_object().ok_or("the claims book is no map of grants")?;
    Ok(grants.iter().filter(|(_, v)| fleetd_infra::claimsbook::live(v, now))
        .map(|(k, v)| json!({"resource": k, "holder": sv(v, "holder"), "left_s": v.get("exp_wall").and_then(Value::as_f64).map(|end| (end - now) as u64)}))
        .collect())
}

/// The live lane leases among them (`worktree:<repo>:<lane>` -> holder).
pub(crate) fn active_lane_claims(store: &BackingStore, now: f64) -> BTreeMap<(String, String), String> {
    live_claims(store, now).unwrap_or_default().iter().filter_map(|c| {
        let (repo, lane) = sv(c, "resource").strip_prefix("worktree:")?.split_once(':')?;
        let holder = sv(c, "holder");
        Some(((repo.to_owned(), lane.to_owned()), if holder.is_empty() { "held".into() } else { holder.to_owned() }))
    }).collect()
}

/// Read a project's `<path>-wt` lane rooms (as `fab work list` does), every one of them: Lanes and Projects both count these,
/// joining live holders from the custody book. Returns `Some(lanes)` when `<path>-wt` exists (or when the git repo
/// has 0 worktrees and no `-wt` dir, proving 0 lanes), or `None` with `lanes_why` when unread.
pub(crate) fn read_project_lanes(
    repo: &str,
    wt_count: Option<u64>,
    wt_why: Option<&'static str>,
    claims: &BTreeMap<(String, String), String>,
) -> (Option<Vec<Value>>, Option<&'static str>) {
    let trimmed = repo.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return (None, Some("no checkout path"));
    }
    let wt_dir = format!("{}-wt", trimmed.trim_end_matches('/'));
    let token = Path::new(trimmed).file_name().and_then(|n| n.to_str()).unwrap_or("");
    if let Ok(entries) = fs::read_dir(&wt_dir) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().join(".git").exists())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        let lanes: Vec<Value> = names
            .into_iter()
            .map(|lane| {
                let holder = claims.get(&(token.to_owned(), lane.clone()));
                let held = holder.is_some();
                json!({
                    "lane": lane,
                    "holder": holder.map_or("", String::as_str),
                    "state": if held { "held" } else { "idle" },
                    "held": held,
                    "footprint": "worktree",
                })
            })
            .collect();
        return (Some(lanes), None);
    }
    if wt_count == Some(0) {
        return (Some(Vec::new()), None);
    }
    (None, wt_why.or(Some("no -wt lane dir")))
}

fn read_lanes(store: &BackingStore, path: PathBuf) -> PageData {
    match read_json_document(&path, store.limits().max_json_document_bytes) {
        Ok((mut doc, bytes)) => {
            if let Some(map) = doc.get("projects").and_then(Value::as_object) {
                let claims = active_lane_claims(store, now_unix_f64());
                let list: Vec<Value> = map
                    .iter()
                    .map(|(k, v)| {
                        let repo = sv(v, "path");
                        let (wt, wt_why) = lane_worktrees_status(store, repo);
                        let (lanes, lanes_why) = match v.get("lanes").filter(|x| x.is_array()) {
                            Some(existing) => (existing.as_array().cloned(), None),
                            None => read_project_lanes(repo, wt, wt_why, &claims),
                        };
                        json!({
                            "project": k,
                            "worktrees": wt,
                            "worktrees_why": wt_why,
                            "lanes": lanes.map(Value::Array).unwrap_or(Value::Null),
                            "lanes_why": lanes_why,
                            "path": repo,
                        })
                    })
                    .collect();
                if let Some(root) = doc.as_object_mut() { root.insert("projects".into(), Value::Array(list)); }
            }
            ready_doc("project registry", &path, bytes, doc)
        }
        Err(e) => unknown_doc("project registry", &path, &e),
    }
}

/// The boxes and the queue, both from one `fab capacity --json` reply (`stack.fab.capacity_argv`): what fab says now.
fn read_nodes(store: &BackingStore, primary: PathBuf) -> PageData {
    if fab_off(store) {
        let key = store.global_path("settings.json");
        return ready_doc("fab capacity", &key, 0, json!({"nodes": [], "off": NO_FAB, "queue": {"state": "off", "why": NO_FAB}}));
    }
    doc_or(store, "node capacity", primary, |p| {
        let call = PathBuf::from(capacity_call(store).0.join(" "));
        let reply = read_capacity(store);
        // The counts and the readable rows (the page's Queued table) of that reply. Unread rows stay absent.
        let (queue, rows) = queue_facts(&reply);
        let finish = |mut doc: Value| { doc["queue"] = queue; if let Some(rows) = rows { doc["queued"] = rows; } doc };
        let why = match reply {
            Ok((doc, bytes)) => match doc["nodes"].as_array().filter(|a| !a.is_empty()) {
                Some(boxes) => {
                    let nodes: Vec<Value> = boxes.iter().map(live_node).collect();
                    let at = f64_field(&doc, "now").unwrap_or_else(now_unix_f64);
                    return with_vitals(store, ready_doc("fab capacity", &call, bytes, finish(json!({"at": at, "basis": "fab", "nodes": nodes}))));
                }
                None => format!("`{}` named no box", call.display()),
            },
            Err(why) => why,
        };
        let fab = SourceReport::unknown("fab capacity", &call, true, why.clone());
        let upath = store.global_path(".state/utilization.jsonl");
        let mut page = match opt_jsonl(store, &upath) {
            Ok(Some((rows, bytes))) => match rows.last() {
                Some(snap) => {
                    let nodes: Vec<Value> = snap["nodes"].as_array().into_iter().flatten().map(snapshot_node).collect();
                    ready_doc("node capacity", &upath, bytes, finish(json!({"at": snap["at"], "basis": "snapshot", "why": why, "nodes": nodes})))
                }
                None => missing_doc("node capacity", &upath, NO_MACHINES_YET),
            },
            // No root was ever enrolled and the meter never wrote a row: fab was never set up here. A root lost after
            // use has rows, so it takes the arm above.
            Ok(None) if why.contains("no fabd client root") => return ready_doc("fab capacity", p, 0, json!({"nodes": [], "off": NO_ROOT, "queue": {"state": "off", "why": NO_ROOT}})),
            Ok(None) => missing_doc("node capacity", p, NO_MACHINES_YET),
            Err(e) => unknown_doc("node capacity", &upath, &e),
        };
        page.sources.push(fab);
        if page.state == "ok" { with_vitals(store, page) } else { page }
    })
}

/// Each box's memory and graphics cards beside its fab row, from the vitals document `fleet vitals` writes. fab calls
/// this machine `local` where vitals uses its hostname, so that name is kept as `also`. A document that does not read
/// leaves the boxes without `ram` and `gpu_cards`, and its source says why.
fn with_vitals(store: &BackingStore, mut page: PageData) -> PageData {
    let Some(path) = store.user_cache_fleet().map(|d| d.join("vitals.json")) else { return page };
    let (doc, bytes) = match read_json_document(&path, store.limits().max_json_document_bytes) {
        Ok(read) => read,
        Err(e) => { page.sources.push(SourceReport::unknown("vitals", &path, true, e.to_string())); return page; }
    };
    let here = this_machine_node(&doc).cloned();
    let seen = doc["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    let Some(facts) = page.facts.get_mut("document") else { return page };
    for row in facts["nodes"].as_array_mut().into_iter().flatten() {
        let local = sv(row, "executor") == "local" || sv(row, "host") == "local";
        let Some(v) = seen.iter().find(|v| sv(v, "host") == sv(row, "host")).or(here.as_ref().filter(|_| local)) else { continue };
        if sv(v, "host") != sv(row, "host") { row["also"] = v["host"].clone(); }
        // A box vitals could not reach is written with 0 GB and 0 threads; neither is a reading.
        if let Some(total) = f64_field(v, "ram_gb").filter(|t| *t > 0.0) { row["ram"] = json!({"total_gb": total, "free_gb": size_gb(sv(v, "ram_free"))}); }
        if let Some(n) = f64_field(v, "threads").filter(|n| *n > 0.0) { row["threads"] = json!(n); }
        if v["gpu_cards"].is_array() { row["gpu_cards"] = v["gpu_cards"].clone(); }
    }
    facts["vitals_at"] = fleetd_infra::time::UtcTimestamp::parse_rfc3339(sv(&doc, "generated")).map_or(Value::Null, |t| json!(t.as_unix_f64()));
    page.sources.push(SourceReport::ready("vitals", &path, true, bytes));
    page
}

/// "25.3G" as GB; anything else ("?") is no reading.
fn size_gb(s: &str) -> Option<f64> {
    let s = s.trim();
    let unit = match s.chars().last()? { 'T' => 1024.0, 'G' => 1.0, 'M' => 1.0 / 1024.0, _ => return None };
    s[..s.len() - 1].parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v * unit)
}

/// The budget the free cores are out of. Free beyond it (a quiet-capped box whose physical free exceeds the fleet's
/// claim) has no total to pair with, so it is null: "40 of 28 cores free" cannot be true.
fn budget_for(free: Option<f64>, budget: Option<f64>) -> Value {
    budget.filter(|b| free.is_none_or(|f| f <= *b)).map_or(Value::Null, |b| json!(b))
}

/// One box as fab reports it now, holding only what the page draws.
fn live_node(n: &Value) -> Value {
    let free = f64_field(&n["free"], "cores");
    let keep = |from: &Value, keys: &[&str]| Value::Object(keys.iter().filter_map(|k| from.get(*k).filter(|v| !v.is_null()).map(|v| ((*k).to_owned(), v.clone()))).collect());
    let mut row = keep(n, &["host", "state", "executor", "online_cpus", "probe_error", "roles", "holds", "held"]);
    row["budget_cores"] = budget_for(free, f64_field(n, "budget_cores"));
    row["free"] = json!({"cores": free});
    row["running"] = keep(&n["running"], &["jobs", "claimed_cores", "busy_cores", "busy_unread"]);
    row["probe"] = keep(&n["probe"], &["load", "stale_s"]);
    row
}

/// One box of the utilization meter's row: free_cores is the physical free, claim_cores the fleet's claim
/// (min(budget, quiet)), the only total the row carries.
fn snapshot_node(n: &Value) -> Value {
    let free = f64_field(n, "free_cores");
    json!({
        "host": sv(n, "host"), "state": sv(n, "state"),
        "budget_cores": budget_for(free, f64_field(n, "claim_cores")),
        "free": {"cores": free}, "running": {"jobs": n["running_jobs"].as_u64()}, "probe": {"load": f64_field(n, "load")},
        "roles": n.get("roles").cloned().unwrap_or_else(|| json!([])),
    })
}

/// One `fab capacity --json` reply and its bytes: the resident's own fresh reading of the same argv when it is bound, else
/// that argv run here. A bound reading costs no bytes.
fn read_capacity(store: &BackingStore) -> Result<(Value, u64), String> {
    if fab_off(store) { return Err(NO_FAB.into()); }
    let (argv, timeout_s) = capacity_call(store);
    if let Some(doc) = store.read_fab_capacity_if_bound(&argv).filter(|_| !argv.is_empty()) { return Ok((doc, 0)); }
    run_capacity_argv(&argv, timeout_s).map(|out| (serde_json::from_slice::<Value>(&out).unwrap_or(Value::Null), out.len() as u64))
}

/// fab's queue counts as the Nodes tile's `queue` fact, from `fab capacity --json` (the fab client call the stack's
/// fab layer runs, fleetd-bones stack_pass/layers.rs `fab_client`, default `stack.fab.capacity_argv`, bounded by
/// `stack.fab_timeout_s`): every project's waiting jobs whoever reads, plus the caller-held ones.
/// `{state: ok, queued, unplaced, pin_waiting, hard_pinned, placed, oldest_wait_s, scope}`.
///
/// fabd counts every project's waiting jobs under `placement` (queued unplaced + pin_waiting + hard_pinned), while its
/// `queued` list holds only the rows the reader's binding may read, so the counts are the answer and the list is used
/// only when the counts are absent (an older fab), and then says its scope. The empty case is armed: a read with
/// nothing waiting is 0, state ok. A fab that cannot run, exits non-zero, times out or answers no JSON object is
/// UNKNOWN with its why: the tile says it did not read, never a false "0 queued".
///
/// One capacity reply's two queue facts: those counts, and the readable queued rows (its
/// `queued` list, each row as fab sends it), or None when the call did not answer or sent no list: an explicit [] is a
/// read with nothing waiting, while {} or a string is no list at all. The counts come from `placement` and cover every
/// project, so the table of rows may be shorter than the count and says so by its scope.
fn queue_facts(reply: &Result<(Value, u64), String>) -> (Value, Option<Value>) {
    match reply {
        Ok((doc, _)) => (queue_from_capacity(doc), doc.get("queued").filter(|v| v.is_array()).cloned()),
        Err(why) => (json!({"state": "UNKNOWN", "why": why}), None),
    }
}

/// Whether this box uses no fab (`forge.fab_cli` is empty): then nothing here asks it.
fn fab_off(store: &BackingStore) -> bool {
    opt_doc(store, &store.global_path("settings.json")).ok().flatten().is_some_and(|(s, _)| s.as_object().is_some_and(fleetd_bones::settings::fab_off))
}

/// The fab client call the Nodes reader runs: `stack.fab.capacity_argv` and `stack.fab_timeout_s` from the estate's
/// settings, else the shipped catalog's defaults (fab capacity --json, 10 s).
fn capacity_call(store: &BackingStore) -> (Vec<String>, f64) {
    let settings_doc = opt_doc(store, &store.global_path("settings.json")).ok().flatten().map(|(s, _)| s).unwrap_or(Value::Null);
    let argv: Vec<String> = settings_doc.get("stack.fab.capacity_argv").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_else(|| vec!["fab".into(), "capacity".into(), "--json".into()]);
    let timeout_s = settings_doc.get("stack.fab_timeout_s").and_then(Value::as_f64).filter(|s| s.is_finite() && *s >= 1.0).unwrap_or(10.0);
    (argv, timeout_s)
}

/// Run the capacity argv bounded in time and bytes; its why when it could not run, failed or timed out.
fn run_capacity_argv(argv: &[String], timeout_s: f64) -> Result<Vec<u8>, String> {
    let Some((bin, args)) = argv.split_first() else { return Err("stack.fab.capacity_argv is empty, so no fab call to read the queue".into()) };
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args);
    let shown = argv.join(" ");
    match fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout_s), 4 << 20) {
        Err(e) => Err(format!("`{shown}` could not run: {e}")),
        Ok(g) if !g.finished() => Err(format!("`{shown}` gave no answer in {timeout_s}s (stack.fab_timeout_s)")),
        Ok(g) if !g.ok() => {
            let said = if g.err.is_empty() { String::from_utf8_lossy(&g.out).into_owned() } else { String::from_utf8_lossy(&g.err).into_owned() };
            let first = said.trim().lines().next().unwrap_or("").chars().take(200).collect::<String>();
            Err(format!("`{shown}` exited {}: {first}", g.code().map_or("?".into(), |c| c.to_string())))
        }
        Ok(g) => Ok(g.out),
    }
}

pub(crate) fn read_compact(store: &BackingStore, settings: &crate::settings::ConsoleSettings, op: Option<&crate::live::LocalOp>) -> PageData {
    let (argv, timeout_s) = compact_call(store);
    let call = PathBuf::from(argv.join(" "));
    let census = compact_census(&argv, timeout_s, op);
    let days = census.as_ref().ok().and_then(|(doc, _)| doc.get("days").and_then(Value::as_u64)).unwrap_or(7);
    let extra = compact_extra(store, settings, days as f64);
    let mut data = match census {
        Ok((doc, bytes)) => ready_doc("fleet friction", &call, bytes, doc),
        Err(why) => PageData::unknown(SourceReport::unknown("fleet friction", &call, true, why)),
    };
    for (key, fact) in extra { data.facts.insert(key, fact); }
    data
}

/// The three counts of the Rainbow Compact the census carries no row for, each its own read with its
/// own state: `repeat` the owner's second-time list over the census's window, `wait` fab's queue now
/// (no census row and no job ledger row names a wait, so the read that exists is the door's own),
/// `dead` the default-off census's overdue switches. Each is `unknown` with its why when it does not
/// read, never a 0.
fn compact_extra(store: &BackingStore, settings: &crate::settings::ConsoleSettings, days: f64) -> Vec<(String, Value)> {
    let repeat = crate::said_twice::week(store, settings, days);
    // The census names no wait row and no job ledger row reaches this console, so the wait that exists to read
    // is the door's own right now: the queue the Nodes page reads through the same bound reply.
    let wait = match read_capacity(store) {
        Ok((doc, _)) => {
            let queue = queue_from_capacity(&doc);
            if queue.get("state").and_then(Value::as_str) == Some("ok") {
                json!({"state": "ok", "queued": queue.get("queued").cloned().unwrap_or(Value::Null),
                    "oldest_wait_s": queue.get("oldest_wait_s").cloned().unwrap_or(Value::Null)})
            } else {
                json!({"state": "unknown", "why": queue.get("why").and_then(Value::as_str).unwrap_or("fab capacity did not read").to_owned()})
            }
        }
        Err(why) => json!({"state": if why == NO_FAB { "off" } else { "unknown" }, "why": why}),
    };
    // The same off census the stack's default-off item reads (fleetd-front `residentpasses::Setting::off_census`).
    let dead = fleetd_store::settings::off_census::evaluate_shipped(
        &SettingsDuty::new_at(&store.global_dir(), store.root()),
        crate::home_work::now_s(),
    );
    let dead = match dead {
        Ok(reading) => match reading.plain() {
            Some(plain) => json!({"state": "off", "said": plain}),
            None => json!({"state": "ok", "overdue": reading.overdue.len() as u64, "switches": reading.switches, "source": reading.source, "said": reading.judged.to_string()}),
        },
        Err(why) => json!({"state": "unknown", "why": why}),
    };
    vec![("repeat".to_owned(), repeat), ("wait".to_owned(), wait), ("dead".to_owned(), dead)]
}

/// The census argv the Rainbow Compact reader runs: `console.friction_argv` from the estate's
/// settings, else the shipped default (`fleet friction --days 7 --json`), bounded at 30 s — the live
/// census answers in under a second; the bound is for a cold ledger, never a hang.
fn compact_call(store: &BackingStore) -> (Vec<String>, f64) {
    let settings_doc = opt_doc(store, &store.global_path("settings.json")).ok().flatten().map(|(s, _)| s).unwrap_or(Value::Null);
    let argv: Vec<String> = settings_doc.get("console.friction_argv").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_else(|| vec!["fleet".into(), "friction".into(), "--days".into(), "7".into(), "--json".into()]);
    (argv, 30.0)
}

/// The census document and its size, or in plain words why there is none. The front answers its own `fleet` in process:
/// a `fleet` child of the resident holds no seat key, and the verb refuses a caller without one. Any other argv is run,
/// bounded in time and bytes. What the call itself said stays off the page: it can name a key's place.
fn compact_census(argv: &[String], timeout_s: f64, op: Option<&crate::live::LocalOp>) -> Result<(Value, u64), String> {
    let Some((bin, args)) = argv.split_first() else { return Err("the setting console.friction_argv is empty, so there is no census to ask".into()) };
    let out = match op.filter(|_| bin == "fleet") {
        Some(op) => {
            let reply = op(fleetd_infra::duty::WORDS_OP, Map::from_iter([("words".to_owned(), json!(args))]))
                .map_err(|_| "fleetd refused the console's question for the census of refusals".to_owned())?;
            reply["lines"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n").into_bytes()
        }
        None => {
            let mut cmd = std::process::Command::new(bin);
            cmd.args(args);
            match fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout_s), 8 << 20) {
                Err(_) => return Err("the census of refusals could not be started".into()),
                Ok(g) if !g.finished() => return Err(format!("the census of refusals gave no answer in {timeout_s} seconds")),
                Ok(g) => g.out,
            }
        }
    };
    // A ledger that did not read is an answer too, at a failing exit: its document says so under `unreadable`.
    let mut doc = serde_json::from_slice::<Value>(&out).ok().filter(Value::is_object)
        .ok_or("the census of refusals answered without its numbers")?;
    // Its rungs stand under each seat, and one seat's name is words, "(no seat)", which a reader without a session loses:
    // the page sums over all of them, so the sums are made here.
    if let Some(rungs) = doc["rungs"].as_object() {
        let fires: BTreeMap<&str, BTreeMap<&str, u64>> = rungs.iter().map(|(guard, seats)| {
            let mut sum = BTreeMap::new();
            for (rung, n) in seats.as_object().into_iter().flat_map(Map::values).filter_map(Value::as_object).flatten() {
                *sum.entry(rung.as_str()).or_default() += n.as_u64().unwrap_or(0);
            }
            (guard.as_str(), sum)
        }).collect();
        let fires = json!(fires);
        doc["fires"] = fires;
    }
    Ok((doc, out.len() as u64))
}

/// The queue counts of one `fab capacity --json` reply (fleetd-housekeeping vitals.rs `parse_fab_queue`'s rule): the
/// `placement` counts first, else the readable `queued` rows with their scope, else no answer.
fn queue_from_capacity(doc: &Value) -> Value {
    if let Some(p) = doc.get("placement").and_then(Value::as_object).filter(|p| p.get("queued").is_some_and(Value::is_u64)) {
        let n = |k: &str| p.get(k).and_then(Value::as_u64).unwrap_or(0);
        return json!({
            "state": "ok",
            "queued": n("queued") + n("pin_waiting") + n("hard_pinned"),
            "unplaced": n("queued"), "pin_waiting": n("pin_waiting"), "hard_pinned": n("hard_pinned"),
            "placed": p.get("placed").cloned().unwrap_or(Value::Null),
            "oldest_wait_s": p.get("oldest_wait_s").cloned().unwrap_or(Value::Null),
            "beside_room_min": p.get("beside_room_min").cloned().unwrap_or(Value::Null), "beside_room_h": p.get("beside_room_h").cloned().unwrap_or(Value::Null),
            "scope": "all",
        });
    }
    match doc.get("queued").and_then(Value::as_array) {
        Some(rows) => json!({
            "state": "ok", "queued": rows.len(),
            "scope": doc.get("scope").and_then(Value::as_str).unwrap_or("granted"),
        }),
        None => json!({"state": "UNKNOWN", "why": "fab's capacity answer carries neither placement counts nor a queued list"}),
    }
}

const DRIVES_SKIP_PREFIXES: &[&str] = &["/boot", "/System/Volumes/"];

fn parse_drive_pct(v: &Value) -> u64 {
    if let Some(n) = v.as_u64() { return n; }
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().trim_end_matches('%').trim().parse::<f64>().ok()))
        .filter(|x| x.is_finite() && *x >= 0.0).map_or(0, |f| f.round() as u64)
}

fn read_drives(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "vitals", primary, |p| {
        let Some(cpath) = store.user_cache_fleet().map(|d| d.join("vitals.json")) else { return missing_doc("vitals", p, "no machine vitals yet — `fleet vitals` writes this once it has read the boxes"); };
        match read_json_document(&cpath, store.limits().max_json_document_bytes) {
            Ok((doc, bytes)) if doc.get("boxes").is_some() => ready_doc("vitals", &cpath, bytes, doc),
            Ok((doc, bytes)) => {
                let Some(raw_nodes) = doc.get("nodes").and_then(Value::as_array) else { return unknown_doc("vitals", &cpath, &ReadError::Shape("missing nodes array".into())); };
                let stale_after_s = opt_doc(store, &store.global_path("settings.json")).ok().flatten()
                    .and_then(|(s, _)| s.get("vitals.stale_after_s").and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 1.0).map(|f| f as u64)))).filter(|&n| n > 0).unwrap_or(600);
                let generated = sv(&doc, "generated");
                let age = fleetd_infra::time::UtcTimestamp::parse_rfc3339(generated).zip(fleetd_infra::time::UtcTimestamp::now()).map(|(g, n)| n.as_unix_f64() - g.as_unix_f64());
                let (mut named, mut boxes) = (BTreeSet::new(), Vec::new());
                for n in raw_nodes {
                    let host = sv(n, "host");
                    if host.is_empty() { continue; }
                    named.insert(host.to_owned());
                    let mut disks: Vec<(String, Value)> = n["disks"].as_array().into_iter().flatten().filter_map(|dk| {
                        let mount = sv(dk, "mount");
                        (!DRIVES_SKIP_PREFIXES.iter().any(|pref| mount.starts_with(pref))).then(|| (mount.to_owned(), json!({"mount": mount, "source": sv(dk, "source"), "fs_type": sv2(dk, "fs_type", "fstype"), "used_pct": dk.get("used_pct").map_or(0, parse_drive_pct), "excluded": dk["excluded"].as_bool().unwrap_or(false), "note": sv(dk, "note")})))
                    }).collect();
                    disks.sort_by(|a, b| (a.0 != "/", &a.0).cmp(&(b.0 != "/", &b.0)));
                    boxes.push(json!({"host": host, "drives": n["drives"], "drives_read": n["drives_read"], "drives_said": n["drives_said"], "disks": disks.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "gpu_cards": n.get("gpu_cards").cloned().unwrap_or_else(|| json!([])), "card_booking": n.get("card_booking").cloned().unwrap_or(Value::Null), "gpu": n.get("gpu").cloned().unwrap_or(Value::Null)}));
                }
                // Boxes only the vitals.devices TOML names: what it says they hold, until a pass reads them.
                for b in doc["declared"].as_array().into_iter().flatten() { boxes.push(json!({"host": sv(b, "host"), "drives_said": b["drives_said"], "disks": []})); }
                let (mut seen_unread, mut unread_fab) = (BTreeSet::new(), Vec::new());
                for host in doc["fab_nodes"].as_array().into_iter().flatten().map(|r| sv(r, "host")).filter(|h| !h.is_empty() && !named.contains(*h)) {
                    if seen_unread.insert(host.to_owned()) { unread_fab.push(Value::String(host.to_owned())); }
                }
                ready_doc("vitals", &cpath, bytes, json!({"generated": generated, "age_s": age.map_or(Value::Null, |a| json!(a as i64)), "stale": age.map_or(Value::Null, |a| Value::Bool(a > stale_after_s as f64)), "stale_after_s": stale_after_s, "unread_fab": unread_fab, "devices_error": doc["devices_error"], "boxes": boxes}))
            }
            Err(ReadError::NotFound) => missing_doc("vitals", &cpath, "no machine vitals yet — `fleet vitals` writes this once it has read the boxes"),
            Err(e) => unknown_doc("vitals", &cpath, &e),
        }
    })
}

fn read_settings(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "settings fold", primary, |_| {
        let path = store.global_path("settings.json");
        match read_json_document(&path, store.limits().max_json_document_bytes) {
            Ok((doc, bytes)) => ready_doc("settings fold", &path, bytes, json!({"products": {"fleet": doc.as_object().into_iter().flatten().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| json!({"key": k, "value": v, "source": "host", "doc": ""})).collect::<Vec<_>>(), "fab": []}})),
            Err(e) => unknown_doc("settings fold", &path, &e),
        }
    })
}

/// The seat boot-return facts for the Settings page: the effective mode, order and batch keys (host override when
/// active and unexpired, else the shipped catalog default) and each seat's last boot-progress row from
/// `<global>/.state/seat-wake.json`. Read-only: this is the read side of the owner's choice of how seats come back
/// after a hub restart. The write side is the owner door's own settings writer, which admits the keys that steer no
/// authority and keeps the one that does (`seats.boot_resume_mode` names `seats.manage`) with the verb.
pub(crate) fn read_boot_return(store: &BackingStore) -> PageData {
    const MODE_KEY: &str = "seats.boot_resume_mode";
    const ORDER_KEY: &str = "seats.node_return_order";
    const BATCH_KEY: &str = "seats.node_return_batch";
    static DEFAULTS: std::sync::LazyLock<(Value, Value, Value)> = std::sync::LazyLock::new(|| {
        let def = |k: &str| SHIPPED_FLEET["keys"][k]["default"].clone();
        (def(MODE_KEY), def(ORDER_KEY), def(BATCH_KEY))
    });
    let settings_path = store.global_path("settings.json");
    let wake_path = store.global_path(".state/seat-wake.json");
    let mut facts = Map::new();
    let mut ready = false;
    let now = now_unix_f64();
    match opt_doc(store, &settings_path) {
        Ok(maybe_doc) => {
            let doc_obj = maybe_doc.as_ref().and_then(|(d, _)| d.as_object());
            let resolve = |key: &str, def: &Value| -> (Value, &'static str) {
                if let Some(v) = doc_obj.and_then(|o| fleetd_infra::settings_until::over(o, key, now)) {
                    (v.clone(), "host")
                } else {
                    (def.clone(), "default")
                }
            };
            let (mode, mode_src) = resolve(MODE_KEY, &DEFAULTS.0);
            let (order, order_src) = resolve(ORDER_KEY, &DEFAULTS.1);
            let (batch, batch_src) = resolve(BATCH_KEY, &DEFAULTS.2);
            facts.insert("mode".into(), mode);
            facts.insert("mode_source".into(), Value::String(mode_src.into()));
            facts.insert("order".into(), order);
            facts.insert("order_source".into(), Value::String(order_src.into()));
            facts.insert("batch".into(), batch);
            facts.insert("batch_source".into(), Value::String(batch_src.into()));
            ready = true;
        }
        Err(e) => {
            facts.insert("boot_settings_error".into(), Value::String(e.to_string()));
        }
    }
    match opt_doc(store, &wake_path) {
        Ok(Some((rec, _))) => {
            let rows = rec.get("boot").and_then(Value::as_array).cloned().unwrap_or_default();
            facts.insert("progress".into(), Value::Array(rows));
            facts.insert("done_at".into(), rec.get("done_at").cloned().unwrap_or(Value::Null));
            ready = true;
        }
        Ok(None) => {
            facts.insert("progress".into(), Value::Array(Vec::new()));
        }
        Err(e) => {
            facts.insert("boot_progress_error".into(), Value::String(e.to_string()));
        }
    }
    let report = SourceReport::ready("seat boot return", &wake_path, true, 0);
    let state = if ready { "ok" } else { "unknown" };
    PageData { state: state.into(), sources: vec![report], facts }
}

fn read_big_asks(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "big asks", primary, |p| match follow_latest(store) {
        Ok((path, rows, bytes)) => ready_doc("big asks", &path, bytes, json!({"asks": rows.into_iter().filter(|r| r.kind == "goal" || r.id.starts_with("goal/")).map(|r| json!({"id": r.id, "title": r.title, "status": r.state, "owner": r.owner, "why": r.next})).collect::<Vec<_>>()})),
        Err(e) => unknown_doc("big asks", p, &e),
    })
}

/// The optional parts a person may already have elsewhere, each as the part itself decides it. A row says only "off",
/// "Fleet's own", the other thing's plain name or "not read": never a value, which may be private. The names `name`,
/// `state` and `label` keep the table standing for a reader who is not signed in.
fn optional_parts(value: impl Fn(&str) -> Option<Value>, env: impl Fn(&str) -> Option<String>, on_path: impl Fn(&str) -> bool, asked: Option<&Value>) -> Vec<Value> {
    let text = |key: &str| value(key).and_then(|v| v.as_str().map(|s| s.trim().to_owned()));
    let flag = |key: &str| value(key).and_then(|v| v.as_bool());
    // fleetd-seats/src/host.rs:813 builds the host this names; fleetd-bones/src/panehost.rs:8 reads empty as Orca.
    let panes = text("seats.pane_host").and_then(|word| match word.split('@').next().unwrap_or_default() {
        "" | "orca" => Some("Orca"),
        "tmux" => Some("tmux"),
        "herdr" => Some("herdr"),
        "headless" => Some("off"),
        _ => None,
    });
    // `notify.phone` stands above both legs (fleetd_infra::parts). fleetd-console/src/push.rs:336 sends only on
    // `console.push_enabled` true; fleetd-actuators/src/notify_cli.rs:458 sends nothing at all while
    // alive.notifications is off.
    let notify = value("alive.notifications").is_none_or(|v| v == Value::Bool(true));
    // fleetd-actuators/src/notify_cli.rs:435,449: the first topic word set, unless it is the opt-out word, which quiets
    // the web leg too (:463).
    // The two names are its TOPIC_ENVS; this crate does not link that one.
    let topic = ["FLEET_NTFY_TOPIC", "MELD_NTFY_TOPIC"].iter().find_map(|name| env(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()));
    let opted_out = topic.is_some() && topic == value("notify.opt_out_word").map_or_else(|| Some("off".to_owned()), |v| v.as_str().map(str::to_owned));
    let chosen = text(fleetd_infra::parts::PHONE);
    let reaches = notify && !opted_out;
    let ntfy = reaches && topic.is_some() && fleetd_infra::parts::phone_ntfy(chosen.as_deref());
    let phone = flag("console.push_enabled").map(|push| {
        match (reaches && push && fleetd_infra::parts::phone_web(chosen.as_deref()), ntfy) {
            (true, true) => "Fleet's own and ntfy",
            (true, false) => "Fleet's own",
            (false, true) => "ntfy",
            (false, false) => "off",
        }
    });
    // The other two one-switch parts (fleetd_infra::parts).
    let proxy = Some(match text(fleetd_infra::parts::PROXY).as_deref() {
        Some("theirs") => "yours",
        Some("none") => "off",
        _ => "Fleet's own",
    });
    let release = Some(if fleetd_infra::parts::watch_releases(text(fleetd_infra::parts::RELEASE).as_deref()) { "Fleet's own" } else { "off" });
    // fleetd-housekeeping/src/upgrades.rs: a program is installed by fleet only when a row or a site word says auto.
    let by_itself = ["upgrades.site", "upgrades.dependencies"].iter().filter_map(|key| value(key)).any(|rows| {
        rows.as_array().is_some_and(|rows| rows.iter().filter_map(Value::as_str).filter_map(|row| row.split_once('=')).any(|(_, word)| {
            word.trim() == "auto" || serde_json::from_str::<Value>(word).is_ok_and(|row| row.get("mode").and_then(Value::as_str) == Some("auto"))
        }))
    });
    let upgrades = Some(if release == Some("off") { "off" } else if by_itself { "Fleet's own" } else { "you, when told" });
    // fleetd-console/src/chat.rs:1397-1412: "none" is off, the named server is used, anything else is the browser's
    // own speech, which runs only with console.voice_browser_speech (else the call takes and shows typed words).
    // chat.rs:1934: a server with no URL answers 503 and the call falls back to the browser.
    let voice = |key: &str, server: &str, url: &str| text(key).map(|mode| match mode.as_str() {
        "none" => "off",
        word if word == server && text(url).is_some_and(|u| !u.is_empty()) => "your server",
        _ if flag("console.voice_browser_speech") == Some(true) => "your browser",
        _ => "off",
    });
    // fleetd-console/src/voice_front.rs:164: on when the URL is not empty.
    let front = text("console.voice_front_url").map(|url| if url.is_empty() { "off" } else { "your server" });
    // The one rule (fleetd_infra::cv): only the bare "cv" is looked for here, a named program is shown as the person's.
    let cv = text("sessions.cv_exe").map(|exe| {
        let found = |program: &str| if program != "cv" || on_path("cv") { Ok(program == "cv") } else { Err(fleetd_infra::cv::CV_CLAUSE.to_owned()) };
        match fleetd_infra::cv::with_cv(&exe, found) {
            Err(_) => "off",
            Ok(Ok(true)) => "cv",
            Ok(_) => "your command",
        }
    });
    // fleetd-hooks/src/editcheck.rs: AUTO_COMMAND "auto" is the shipped toolchain pick, not a command of the site's.
    let check = text("edit_check.command").map(|command| {
        let clippy = flag("edit_check.clippy") == Some(true) && text("edit_check.clippy_command").is_some_and(|c| !c.is_empty());
        if command.is_empty() && !clippy {
            "off"
        } else if command == "auto" && !clippy {
            "Fleet's own"
        } else {
            "your command"
        }
    });
    // fleetd-console/src/seat_walk.rs:131: the command's first word names the tool; an empty list names none.
    let assistant = value("assistant.command").and_then(|v| v.as_array().map(|words| if words.is_empty() { "off" } else { "your command" }));
    // fleetd-planner/src/settings.rs `meter_off`; fleetd-bones/src/settings.rs `fab_off`; fleetd-seats/src/start/env.rs `carry_off`.
    let meters = text("usage.meters").map(|word| match word.as_str() { "none" => "off", "orca" => "Orca", _ => "Fleet's own" });
    let fab = text("forge.fab_cli").map(|name| if name.is_empty() { "off" } else { "fab" });
    let carry = text("carry.plugin_dir").map(|dir| match dir.as_str() { "none" => "off", "" => "Fleet's own", _ => "your plugin" });
    // fleetd-console/src/listen.rs:49: a blank address binds none.
    let tailnet = text("console.tailnet_bind").map(|bind| if bind.is_empty() { "off" } else { "Tailscale" });
    // The regular pass asks the program (fleetd-front residentpasses.rs); this page only reads what it kept.
    let (computer, computer_why) = fleetd_infra::computer_use::said(&text(fleetd_infra::computer_use::KEY).unwrap_or_default(), asked);
    let mut parts: Vec<Value> = [
        ("Terminal windows", panes, "Seats run with no window to watch", "seats.pane_host"),
        ("Phone messages", phone, "Cards wait on the console", fleetd_infra::parts::PHONE),
        ("Model proxy", proxy, "Fleet starts and watches no proxy", fleetd_infra::parts::PROXY),
        ("Release watch", release, "Fleet asks for no new release, its own included", fleetd_infra::parts::RELEASE),
        ("New versions of the programs", upgrades, "Nobody installs them, and nobody is told", "upgrades.site"),
        ("Voice input", voice("console.voice_stt", "parakeet", "console.voice_stt_url"), "A call takes typed words", "console.voice_stt"),
        ("Voice output", voice("console.voice_tts", "kokoro", "console.voice_kokoro_url"), "A call shows replies as text", "console.voice_tts"),
        ("Fast voice answers", front, "No quick model answers first", "console.voice_front_url"),
        ("Session search (cv)", cv, "No search of past sessions", "sessions.cv_exe"),
        ("Check after each edit", check, "Nothing checks an edit by itself", "edit_check.command"),
        ("Assistant tool", assistant, "No tool is suggested to seats", "assistant.command"),
        ("AI usage meters", meters, "No plan's use is read, and Capacity stays empty", "usage.meters"),
        ("Builds on other machines (fab)", fab, "Machines says not set up", "forge.fab_cli"),
        ("Compaction plugin", carry, "Agents compact the way their own program does", "carry.plugin_dir"),
        ("Private network", tailnet, "The console answers this computer only", "console.tailnet_bind"),
    ]
    .into_iter()
    .map(|(name, now, means, key)| json!({"name": name, "state": now.unwrap_or("not read"), "label": means, "key": key}))
    .collect();
    let means = computer_why.unwrap_or_else(|| "No agent works a screen or a browser through Fleet".to_owned());
    parts.push(json!({"name": "Computer use", "state": computer.unwrap_or_else(|| "not read".to_owned()), "label": means, "key": fleetd_infra::computer_use::KEY}));
    parts
}

/// The Switches page: each switch and the review rate as the settings hold them, an unset one at the catalog's own default.
fn read_actuators(store: &BackingStore) -> PageData {
    let path = store.global_path("settings.json");
    // No settings file is a new install with nothing set, where every default holds; one that does not read stays unknown.
    match opt_doc(store, &path).map(|found| found.unwrap_or((Value::Null, 0))) {
        Ok((doc, bytes)) => {
            const RATE: &str = "actuators.sampling.rate_pct";
            let settings = doc.as_object().cloned().unwrap_or_default();
            let product = SettingsDuty::new_at(&store.global_dir(), store.root()).fold().get("fleet").cloned();
            let shipped = || product.as_ref().and_then(|p| p.lookup(RATE, None)).map(|(v, _)| val::to_serde(&v));
            let (rate, source) = match settings.get(RATE) { Some(v) => (v.clone(), "set"), None => (shipped().unwrap_or(Value::Null), "the default") };
            let value = |key: &str| settings.get(key).cloned().or_else(|| product.as_ref().and_then(|p| p.lookup(key, None)).map(|(v, _)| val::to_serde(&v)));
            let parts = optional_parts(value, |name| std::env::var(name).ok(), |name| fleetd_seats::recipe::which_on_path(name).is_some(), fleetd_infra::computer_use::record(&store.global_dir()).as_ref());
            ready_doc("actuators", &path, bytes, json!({"parts": parts, "toggles": toggle_rows(&settings, product.as_ref(), &TOGGLES), "sampling": {"rate_pct": rate, "key": RATE, "source": source}}))
        }
        Err(e) => unknown_doc("actuators", &path, &e),
    }
}

fn read_plan(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "planner read-out", primary, |p| match follow_latest(store) {
        Ok((path, rows, bytes)) => {
            let items: Vec<Value> = rows.into_iter().filter(|r| !is_closed(&r.state)).map(|r| json!({
                "id": r.id, "project": if r.project.is_empty() { &r.about } else { &r.project },
                "title": r.title, "priority": r.priority, "state": r.state, "why": r.next,
                "estimate": {"none": "not ported"},
                "observed": {"state": "not read"},
            })).collect();
            let (tot, up, free) = latest_node_summary(store);
            let res = if tot > 0 { json!({"state": "ok", "nodes": tot, "nodes_up": up, "free_cores": free, "seats": 0, "free_seats": 0, "free_lanes": 0, "basis": "utilization snapshot"}) }
                else { json!({"state": "unknown", "why": "utilization snapshot unread"}) };
            let n = items.len();
            ready_doc("planner read-out", &path, bytes, json!({
                "state": "ok",
                "read_at": now_unix_f64(),
                "items": items,
                "resources": res,
                "team": {"items": n, "demand_why": "no past-lands estimator in fleet 0.1 yet"},
                "observed": {"state": "not read", "why": "no transcript-activity reader in fleet 0.1 yet"},
            }))
        }
        Err(e) => unknown_doc("planner read-out", p, &e),
    })
}

const CORES_MAX_GAP_S: f64 = 180.0;
const HUB_LEDGER_TAIL_MAX: u64 = 4096;
fn f64_field(v: &Value, k: &str) -> Option<f64> { v.get(k).and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))).filter(|x| x.is_finite()) }

/// This machine's own row in a node list: fabd's local executor row, else the row named `local`, else the row named as this machine.
fn this_machine_node(doc: &Value) -> Option<&Value> {
    let rows: Vec<&Value> = doc["nodes"].as_array().into_iter().flatten().collect();
    if let Some(n) = rows.iter().copied().find(|n| sv(n, "executor") == "local").or_else(|| rows.iter().copied().find(|n| sv(n, "host") == "local")) {
        return Some(n);
    }
    let me = crate::listen::machine_short_hostname();
    if me.is_empty() { return None; }
    rows.iter().copied().find(|n| sv(n, "host").to_ascii_lowercase().split('.').next() == Some(me.as_str()))
}

/// This machine's load and core count from the boxes fab named; none when it named no row for this machine.
fn fab_local_load(doc: &Value) -> (Option<f64>, Option<u64>) {
    let Some(n) = this_machine_node(doc) else { return (None, None) };
    let load1 = f64_field(n.get("probe").unwrap_or(&Value::Null), "load");
    let cores = n.get("online_cpus").and_then(Value::as_u64).filter(|&c| c > 0);
    (load1, cores)
}

/// Tail-read the last fresh row of `hub-load-ledger.tsv` (path from `hub_load_guard.ledger_path`, resolved under
/// `store.user_home()` so isolated test fixtures stay isolated). Returns `(idle_pct, load1, cores)`.
fn read_hub_load_ledger(store: &BackingStore, now: f64) -> Option<(Option<f64>, Option<f64>, Option<u64>)> {
    use std::io::{Read, Seek, SeekFrom};
    let home = store.user_home()?;
    let raw_path = opt_doc(store, &store.global_path("settings.json"))
        .ok()
        .flatten()
        .and_then(|(s, _)| s.get("hub_load_guard.ledger_path").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "~/.local/state/fleet/runaway-reaper/hub-load-ledger.tsv".to_owned());
    let path = if let Some(rel) = raw_path.strip_prefix("~/") {
        home.join(rel)
    } else if raw_path.starts_with('/') && Path::new(&raw_path).starts_with(&home) {
        PathBuf::from(raw_path)
    } else {
        return None;
    };
    let mut file = open_read(&path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let start = len.saturating_sub(HUB_LEDGER_TAIL_MAX);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let cols: Vec<&str> = line.split('\t').collect();
    let ts = fleetd_infra::time::UtcTimestamp::parse_rfc3339(cols.first()?.trim())?.as_unix_f64();
    if !(0.0..=CORES_MAX_GAP_S).contains(&(now - ts)) {
        return None;
    }
    let load1 = cols.get(1).and_then(|s| s.trim().parse::<f64>().ok()).filter(|v| v.is_finite());
    let (mut idle_pct, mut cores) = (None, None);
    for col in cols.iter().skip(2) {
        if let Some(after) = col.split("busy ").nth(1) {
            if let Some(pair) = after.split_whitespace().next() {
                if let Some((b_s, c_s)) = pair.split_once('/') {
                    if let (Ok(busy), Ok(c)) = (b_s.parse::<f64>(), c_s.parse::<u64>()) {
                        if busy.is_finite() && c > 0 {
                            cores = Some(c);
                            let idle = ((1.0 - (busy / c as f64)) * 100.0).clamp(0.0, 100.0);
                            idle_pct = Some((idle * 10.0).round() / 10.0);
                        }
                    }
                }
            }
        }
    }
    Some((idle_pct, load1, cores))
}

/// `boxes`: the /nodes document the same draw read, so one draw asks fab once.
fn read_hub_capacity(store: &BackingStore, boxes: &Value) -> Value {
    let now = now_unix_f64();
    let (mut load1, mut cores) = store.user_cache_fleet().and_then(|d| opt_doc(store, &d.join("vitals.json")).ok().flatten())
        .and_then(|(doc, _)| this_machine_node(&doc).map(|n| (f64_field(n, "load"), n.get("threads").and_then(Value::as_u64).filter(|&c| c > 0)))).unwrap_or((None, None));
    if load1.is_none() { load1 = opt_jsonl(store, &store.global_path(".state/utilization.jsonl")).ok().flatten().and_then(|(rows, _)| rows.last().and_then(|s| this_machine_node(s).and_then(|n| f64_field(n, "load")))); }
    // fabd's own probe of this machine, when a source above left load or cores unread and the boxes are fab's live answer.
    // An unread load is not the same as a quiet hub.
    let fab_probed = load1.is_none() || cores.is_none();
    if fab_probed {
        let (fab_load, fab_cores) = if boxes["basis"] == "fab" { fab_local_load(boxes) } else { (None, None) };
        if load1.is_none() { load1 = fab_load; }
        if cores.is_none() { cores = fab_cores; }
    }
    let mut cores_read_err = false;
    let (mut idle_pct, idle_window_s, mut why) = match opt_doc(store, &store.global_path(".state/pressure-watch-cores.json")) {
        Ok(Some((doc, _))) => match (doc.get("pct").and_then(Value::as_f64).filter(|v| v.is_finite() && (0.0..=100.0).contains(v)), doc.get("pct_at").and_then(Value::as_f64).filter(|v| v.is_finite())) {
            (Some(p), Some(t)) if (0.0..=CORES_MAX_GAP_S).contains(&(now - t)) => (Some(((100.0 - p) * 10.0).round() / 10.0), doc.get("pct_window").and_then(Value::as_f64).filter(|v| v.is_finite()), None),
            _ => (None, None, Some("no fresh /proc/stat sample (pressure-watch-cores.json stale or incomplete)".to_owned())),
        },
        Ok(None) => (None, None, Some("no fresh /proc/stat sample (pressure-watch-cores.json absent)".to_owned())),
        Err(e) => {
            cores_read_err = true;
            (None, None, Some(format!("pressure-watch-cores.json unread: {e}")))
        }
    };
    if !cores_read_err && (idle_pct.is_none() || load1.is_none() || cores.is_none()) {
        if let Some((l_idle, l_load1, l_cores)) = read_hub_load_ledger(store, now) {
            if idle_pct.is_none() && l_idle.is_some() {
                idle_pct = l_idle;
                why = None;
            }
            if load1.is_none() { load1 = l_load1; }
            if cores.is_none() { cores = l_cores; }
        }
    }
    if idle_pct.is_some() && !fab_probed && (load1.is_none() || cores.is_none()) { why = Some("cores arm sample (hub load/cores unread)".to_owned()); }
    json!({"idle_pct": idle_pct, "idle_window_s": idle_window_s, "load1": load1, "cores": cores, "why": why})
}

fn pulse_lands(summary: Result<LandSummary, String>) -> Value {
    match summary {
        Ok(s) => json!({"state": "ok", "repos": s.repos, "day": s.day, "stopped": s.stopped, "newest": s.newest.map(|(age, repo)| json!({"age_s": age, "repo": repo}))}),
        Err(why) => json!({"state": "UNKNOWN", "pending": why == crate::engine_lands::STILL_READING, "why": why}),
    }
}

pub(crate) fn recount_pulse_lands(data: &mut crate::cache::Held, store: &BackingStore) {
    let mut now = PageData::clone(data);
    let Some(snap) = now.facts.get_mut("rows").and_then(Value::as_array_mut).and_then(|r| r.iter_mut().find(|r| r.get("lands").is_some())) else { return };
    let lands = pulse_lands(land_summary(store));
    let pending = lands["pending"] == true;
    snap["lands"] = lands;
    now.sources.retain(|s| s.why.as_deref() != Some(crate::engine_lands::STILL_READING));
    if pending {
        now.sources.push(SourceReport::unknown("landing log", &store.global_path("land"), true, crate::engine_lands::STILL_READING));
    }
    *data = now.into();
}

pub(crate) fn read_pulse(store: &BackingStore) -> PageData {
    let path = store.global_path("capacity.json");
    let boxes = read_nodes(store, path.clone());
    let nodes = boxes.facts.get("document").map_or(Value::Null, crate::home_work::node_counts);
    if boxes.state != "ok" || nodes["total"].as_u64().unwrap_or(0) == 0 {
        // The boxes' own reason, never "not found": the page hold reads a not-found page again on every visit, and this
        // read starts a fab command.
        let why = boxes.sources.iter().find_map(|s| s.why.as_deref()).or(nodes["off"].as_str()).unwrap_or(NO_MACHINES_YET);
        return missing_doc("pulse", &path, why);
    }
    let pace = "live utilization snapshot";
    let lands = pulse_lands(land_summary(store));
    let mut sources = boxes.sources.clone();
    if lands["pending"] == true {
        sources.push(SourceReport::unknown("landing log", &store.global_path("land"), true, crate::engine_lands::STILL_READING));
    }
    let now = now_unix_f64();
    let (pool_state, pool_why, pool_rows, pool_age_s) = read_quota_pools(store, now, &mut sources);
    let pools = if pool_state == "ok" && !pool_rows.is_empty() {
        json!({"rooms": pool_rows})
    } else {
        json!({"rooms": null, "why": pool_why.unwrap_or_else(|| "credential rooms unread".to_owned())})
    };
    let mut snap = Map::from_iter([
        ("read_at".into(), json!(now)),
        ("capacity".into(), json!({"hub": read_hub_capacity(store, boxes.facts.get("document").unwrap_or(&Value::Null)), "pools": pools, "pace": pace})),
        ("nodes".into(), nodes),
        ("lands".into(), lands),
        ("lanes".into(), json!({"state": "UNKNOWN", "why": "capacity is reported per seat"})),
    ]);
    if let Some(a) = pool_age_s {
        snap.insert("age_s".into(), json!(a));
    }
    PageData::ready(sources, Map::from_iter([("rows".into(), Value::Array(vec![Value::Object(snap)]))]))
}

const WHISPER_CACHE_MAX_FILES: usize = 256;

struct WhisperLine {
    start: u64,
    parsed: Result<Value, String>,
}

struct WhisperTailEntry {
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    offset: u64,
    file_len: u64,
    max_bytes: usize,
    max_rows: usize,
    skip_until_nl: bool,
    lines: std::collections::VecDeque<WhisperLine>,
    trailing: Option<WhisperLine>,
    last_used: u64,
    approx_bytes: usize,
}

#[derive(Default)]
struct WhisperTailCache {
    files: std::collections::HashMap<PathBuf, WhisperTailEntry>,
    tick: u64,
    bytes: usize,
}

struct WhisperChunk {
    lines: Vec<WhisperLine>,
    trailing: Option<WhisperLine>,
    next_offset: u64,
    skip_until_nl: bool,
}

static WHISPER_CACHE: std::sync::OnceLock<std::sync::Mutex<WhisperTailCache>> =
    std::sync::OnceLock::new();

fn whisper_line_bytes(line: &WhisperLine) -> usize {
    use fleetd_infra::heap::HeapSize;
    std::mem::size_of::<WhisperLine>().saturating_add(match &line.parsed {
        Ok(v) => v.heap_bytes(),
        Err(s) => s.heap_bytes(),
    })
}

fn whisper_entry_bytes(path: &Path, entry: &WhisperTailEntry) -> usize {
    let mut total = path
        .as_os_str()
        .len()
        .saturating_add(std::mem::size_of::<WhisperTailEntry>());
    for line in &entry.lines {
        total = total.saturating_add(whisper_line_bytes(line));
    }
    if let Some(t) = &entry.trailing {
        total = total.saturating_add(whisper_line_bytes(t));
    }
    total
}

fn whisper_cache_census() -> fleetd_infra::heap::Reading {
    let base = fleetd_infra::heap::Reading::new(
        "console.estate.whispers",
        "estate_readers.rs:WHISPER_CACHE",
        "WHISPER_CACHE_MAX_FILES",
    )
    .bound(WHISPER_CACHE_MAX_FILES);
    match WHISPER_CACHE.get() {
        Some(lock) => base.read(lock, |r, c| r.entries(c.files.len()).bytes(c.bytes as u64)),
        None => base.entries(0).bytes(0),
    }
}

fn whisper_cache() -> &'static std::sync::Mutex<WhisperTailCache> {
    WHISPER_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![whisper_cache_census()]));
        std::sync::Mutex::new(WhisperTailCache::default())
    })
}

fn evict_whisper_path(path: &Path) {
    if let Some(lock) = WHISPER_CACHE.get() {
        let mut c = lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(old) = c.files.remove(path) {
            c.bytes = c.bytes.saturating_sub(old.approx_bytes);
        }
    }
}

fn parse_whisper_chunk(
    buf: &[u8],
    seek_off: u64,
    skip_first_line: bool,
    max_rows: usize,
) -> WhisperChunk {
    let (slice, base_off) = if skip_first_line {
        match buf.iter().position(|&b| b == b'\n') {
            Some(nl) => (&buf[nl + 1..], seek_off + (nl as u64) + 1),
            None => {
                return WhisperChunk {
                    lines: Vec::new(),
                    trailing: None,
                    next_offset: seek_off + buf.len() as u64,
                    skip_until_nl: true,
                };
            }
        }
    } else {
        (buf, seek_off)
    };
    let complete_end = slice.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut raw_lines: Vec<(u64, &[u8])> = Vec::new();
    let mut pos = 0usize;
    for raw in slice[..complete_end].split(|&b| b == b'\n') {
        let line_start = base_off + pos as u64;
        pos += raw.len() + 1;
        if !raw.is_empty() {
            raw_lines.push((line_start, raw));
        }
    }
    let keep_from = raw_lines.len().saturating_sub(max_rows);
    let lines = raw_lines[keep_from..]
        .iter()
        .map(|&(start, raw)| WhisperLine {
            start,
            parsed: serde_json::from_slice::<Value>(raw).map_err(|e| e.to_string()),
        })
        .collect();
    let tail = &slice[complete_end..];
    let trailing = if tail.is_empty() {
        None
    } else {
        Some(WhisperLine {
            start: base_off + complete_end as u64,
            parsed: serde_json::from_slice::<Value>(tail).map_err(|e| e.to_string()),
        })
    };
    WhisperChunk {
        lines,
        trailing,
        next_offset: base_off + complete_end as u64,
        skip_until_nl: false,
    }
}

fn project_whisper_tail(entry: &WhisperTailEntry) -> Result<(Vec<Value>, u64), ReadError> {
    let start = entry.file_len.saturating_sub(entry.max_bytes as u64);
    let bytes_read = entry.file_len.min(entry.max_bytes as u64);
    let mut out = Vec::new();
    for line in entry
        .lines
        .iter()
        .chain(entry.trailing.iter())
        .rev()
        .take(entry.max_rows)
    {
        if start > 0 && line.start <= start {
            break;
        }
        match &line.parsed {
            Ok(val) => out.push(val.clone()),
            Err(why) => return Err(ReadError::Shape(why.clone())),
        }
    }
    out.reverse();
    Ok((out, bytes_read))
}

fn map_whisper_io(e: std::io::Error) -> ReadError {
    if e.kind() == std::io::ErrorKind::NotFound {
        ReadError::NotFound
    } else {
        ReadError::Io(e.to_string())
    }
}

fn read_whisper_tail_cached(
    path: &Path,
    max_bytes: usize,
    max_rows: usize,
) -> Result<(Vec<Value>, u64), ReadError> {
    use std::collections::VecDeque;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;

    for attempt in 0..2 {
        let smeta = fs::symlink_metadata(path).map_err(|e| {
            evict_whisper_path(path);
            map_whisper_io(e)
        })?;
        if !smeta.file_type().is_file() {
            evict_whisper_path(path);
            return Err(ReadError::Io("not a regular file".into()));
        }
        let (sdev, sino, slen) = (smeta.dev(), smeta.ino(), smeta.len());
        let smtime = (smeta.mtime(), smeta.mtime_nsec());

        let resume = {
            let mut guard = whisper_cache().lock().unwrap_or_else(|p| p.into_inner());
            let mut hit = false;
            let mut next_resume = None;
            if let Some(entry) = guard.files.get(path) {
                let same_id = entry.dev == sdev
                    && entry.ino == sino
                    && entry.max_bytes == max_bytes
                    && entry.max_rows == max_rows;
                if same_id && entry.file_len == slen && entry.mtime == smtime {
                    hit = true;
                } else if attempt == 0
                    && same_id
                    && slen > entry.file_len
                    && smtime >= entry.mtime
                    && slen.saturating_sub(entry.offset) <= max_bytes as u64
                {
                    next_resume = Some((entry.dev, entry.ino, entry.offset, entry.skip_until_nl));
                }
            }
            if hit {
                guard.tick = guard.tick.saturating_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.files.get_mut(path) {
                    entry.last_used = tick;
                    return project_whisper_tail(entry);
                }
            }
            next_resume
        };

        let mut file = open_read(path).map_err(|e| {
            evict_whisper_path(path);
            map_whisper_io(e)
        })?;
        let fmeta = file.metadata().map_err(|e| {
            evict_whisper_path(path);
            map_whisper_io(e)
        })?;
        if !fmeta.is_file() {
            evict_whisper_path(path);
            return Err(ReadError::Io("not a regular file".into()));
        }
        let (fdev, fino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
        let fmtime = (fmeta.mtime(), fmeta.mtime_nsec());
        let (seek_off, skip_first_line, is_resume) = match resume {
            Some((edev, eino, eoff, eskip))
                if fdev == edev
                    && fino == eino
                    && flen >= eoff
                    && flen.saturating_sub(eoff) <= max_bytes as u64 =>
            {
                (eoff, eskip, true)
            }
            _ => {
                let start = flen.saturating_sub(max_bytes as u64);
                (start, start > 0, false)
            }
        };
        if seek_off > 0 {
            file.seek(SeekFrom::Start(seek_off)).map_err(|e| {
                evict_whisper_path(path);
                map_whisper_io(e)
            })?;
        }
        let to_read = flen.saturating_sub(seek_off);
        let mut buf = Vec::with_capacity(usize::try_from(to_read.min(max_bytes as u64)).unwrap_or(0));
        (&file).take(to_read).read_to_end(&mut buf).map_err(|e| {
            evict_whisper_path(path);
            map_whisper_io(e)
        })?;
        if buf.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed_range(&file, seek_off, buf.len() as u64);
        }
        let new_file_len = seek_off + buf.len() as u64;
        let chunk = parse_whisper_chunk(&buf, seek_off, skip_first_line, max_rows);

        let mut guard = whisper_cache().lock().unwrap_or_else(|p| p.into_inner());
        guard.tick = guard.tick.saturating_add(1);
        let tick = guard.tick;
        if is_resume {
            let mut updated_delta: Option<(usize, usize)> = None;
            let mut res: Option<Result<(Vec<Value>, u64), ReadError>> = None;
            if let Some(entry) = guard.files.get_mut(path) {
                let same_id = entry.dev == fdev
                    && entry.ino == fino
                    && entry.max_bytes == max_bytes
                    && entry.max_rows == max_rows;
                if same_id && entry.offset == seek_off {
                    let old_bytes = entry.approx_bytes;
                    entry.lines.extend(chunk.lines);
                    while entry.lines.len() > max_rows {
                        entry.lines.pop_front();
                    }
                    entry.trailing = chunk.trailing;
                    entry.offset = chunk.next_offset;
                    entry.file_len = new_file_len;
                    entry.mtime = fmtime;
                    entry.skip_until_nl = chunk.skip_until_nl;
                    entry.last_used = tick;
                    let new_bytes = whisper_entry_bytes(path, entry);
                    entry.approx_bytes = new_bytes;
                    updated_delta = Some((old_bytes, new_bytes));
                    res = Some(project_whisper_tail(entry));
                } else if same_id && entry.file_len >= new_file_len {
                    entry.last_used = tick;
                    res = Some(project_whisper_tail(entry));
                }
            }
            if let Some((old_b, new_b)) = updated_delta {
                guard.bytes = guard.bytes.saturating_sub(old_b).saturating_add(new_b);
            }
            if let Some(out) = res {
                return out;
            }
            continue;
        }
        if !guard.files.contains_key(path) && guard.files.len() >= WHISPER_CACHE_MAX_FILES {
            let oldest = guard
                .files
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone());
            if let Some(evicted) = oldest.and_then(|k| guard.files.remove(&k)) {
                guard.bytes = guard.bytes.saturating_sub(evicted.approx_bytes);
            }
        }
        let mut entry = WhisperTailEntry {
            dev: fdev,
            ino: fino,
            mtime: fmtime,
            offset: chunk.next_offset,
            file_len: new_file_len,
            max_bytes,
            max_rows,
            skip_until_nl: chunk.skip_until_nl,
            lines: VecDeque::from(chunk.lines),
            trailing: chunk.trailing,
            last_used: tick,
            approx_bytes: 0,
        };
        entry.approx_bytes = whisper_entry_bytes(path, &entry);
        let out = project_whisper_tail(&entry);
        let add_bytes = entry.approx_bytes;
        if let Some(old) = guard.files.insert(path.to_path_buf(), entry) {
            guard.bytes = guard.bytes.saturating_sub(old.approx_bytes);
        }
        guard.bytes = guard.bytes.saturating_add(add_bytes);
        return out;
    }
    Err(ReadError::Io("concurrent whisper fire log update".into()))
}

fn ready_whispers(path: &Path, bytes: u64, rows: Vec<Value>) -> PageData {
    let (rows, unplaced) = crate::live::join_checks(rows);
    let mut data = ready_rows("whisper fire log", path, bytes, rows);
    if unplaced > 0 { data.facts.insert("checks_unplaced".into(), json!(unplaced)); }
    data
}

fn read_whispers(store: &BackingStore, primary: PathBuf) -> PageData {
    let lim = store.limits();
    match read_whisper_tail_cached(&primary, lim.max_log_read_bytes, lim.max_log_rows) {
        Ok((rows, bytes)) => return ready_whispers(&primary, bytes, rows),
        Err(ReadError::NotFound) => {}
        Err(e) => return unknown_doc("whisper fire log", &primary, &e),
    }
    let dir = store.global_path(".state/whisper-fires");
    let Ok(entries) = fs::read_dir(&dir) else { return unknown_doc("whisper fire log", &primary, &ReadError::NotFound) };
    let mut files: Vec<(u64, PathBuf)> = entries.flatten().filter_map(|e| {
        let ep = e.path();
        (ep.extension().and_then(|x| x.to_str()) == Some("jsonl")).then(|| (mtime_s(&ep), ep))
    }).collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let (mut rows, mut bytes) = (Vec::new(), 0u64);
    let per_bytes = (lim.max_log_read_bytes / 8).max(4096);
    let per_rows = (lim.max_log_rows / 8).clamp(4, 32);
    for (_, fp) in files.into_iter().take(24) {
        if rows.len() >= lim.max_log_rows { break; }
        if let Ok((mut part, b)) = read_whisper_tail_cached(&fp, per_bytes, per_rows) {
            bytes += b;
            rows.append(&mut part);
        }
    }
    if rows.is_empty() { unknown_doc("whisper fire log", &dir, &ReadError::NotFound) } else { ready_whispers(&dir, bytes, rows) }
}

fn mask_identity(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) if !local.is_empty() && !domain.is_empty() => {
            let first = local.chars().next().unwrap_or('?');
            format!("{first}\u{2026}@{domain}")
        }
        _ => email.to_owned(),
    }
}

use fleetd_infra::time::now_epoch as now_unix_f64;

fn fnum(v: &Value, k: &str) -> Option<f64> { v.get(k).and_then(Value::as_f64) }

fn pick_primary_gauge(v: &Value) -> Option<&Value> {
    let gauges = v["gauges"].as_array()?;
    gauges.iter().find(|g| sv(g, "kind") == "period" || sv(g, "label") == "7d").or_else(|| gauges.first())
}

fn project_even_pace_pool(p: &Value, now: f64) -> Value {
    let state = match sv(p, "state") { "" => "UNKNOWN", s => s };
    let known = matches!(state, "AHEAD" | "BEHIND" | "ON PACE" | "SPENT");
    let fold_room = p.get("fold").and_then(|f| f.get("room")).filter(|r| r.is_object());
    let fold_unread_n = fold_room.and_then(|r| r.get("unread")).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let fold_unread = fold_unread_n > 0;
    let mut left_pct = if let Some(pct) = fold_room.filter(|_| !fold_unread).and_then(|r| fnum(r, "pct")) {
        Some(pct)
    } else if known || (p.get("quota_known").and_then(Value::as_bool) == Some(true) && p.get("takeability_known").and_then(Value::as_bool) == Some(true)) {
        fnum(p, "remaining_pct")
    } else {
        None
    };
    if state == "SPENT" && left_pct.is_none() { left_pct = Some(0.0); }
    let left_floor_pct = if left_pct.is_none() && fold_unread {
        fold_room.and_then(|r| fnum(r, "pct"))
    } else {
        None
    };
    let capacity_pct = fold_room.and_then(|r| fnum(r, "of_pct")).or_else(|| fnum(p, "capacity_pct")).filter(|c| *c > 0.0);
    let act = if state == "SPENT" { Value::String("spent".into()) } else { Value::Null };
    let says = match sv(p, "why") {
        w if !w.is_empty() => w.to_owned(),
        _ if state == "UNKNOWN" => "no reading".into(),
        _ => fnum(p, "actual_pct_per_h").map_or_else(String::new, |r| format!("pace {r:.1}%/h")),
    };
    let member_labels = p.get("member_labels").and_then(Value::as_object);
    fn index_by_label(arr: Option<&Vec<Value>>) -> BTreeMap<&str, Option<&Value>> {
        let mut out: BTreeMap<&str, Option<&Value>> = BTreeMap::new();
        for a in arr.into_iter().flatten() {
            if let Some(lbl) = a.get("label").and_then(Value::as_str) {
                out.entry(lbl).and_modify(|slot| *slot = None).or_insert(Some(a));
            }
        }
        out
    }
    let details = index_by_label(p["account_details"].as_array());
    let rw_accounts = index_by_label(p.pointer("/reset_walk/accounts").and_then(Value::as_array));
    let fold_accounts = index_by_label(p.pointer("/fold/accounts").and_then(Value::as_array));
    let fold_out: BTreeSet<&str> = p.pointer("/fold/room/out")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|o| o.get("label").and_then(Value::as_str))
        .collect();
    let fold_next_at = p.pointer("/fold/next_reset/at").and_then(Value::as_f64);
    let mut fold_next_refills: BTreeMap<&str, Option<f64>> = BTreeMap::new();
    let mut next_refill_left_sum = 0.0f64;
    let mut next_refill_left_ok = false;
    if let Some(refills) = p.pointer("/fold/next_reset/refills").and_then(Value::as_array) {
        if !refills.is_empty() {
            next_refill_left_ok = true;
            for r in refills {
                let lbl = r.get("label").and_then(Value::as_str);
                let used = fnum(r, "used_pct");
                if let Some(l) = lbl {
                    fold_next_refills.insert(l, used);
                }
                if let Some(u) = used {
                    let sz = lbl.and_then(|l| rw_accounts.get(l).copied().flatten())
                        .and_then(|a| fnum(a, "size"))
                        .unwrap_or(1.0);
                    next_refill_left_sum += (100.0 - u).clamp(0.0, 100.0) * sz;
                } else {
                    next_refill_left_ok = false;
                }
            }
        }
    }
    let plans: BTreeSet<&str> = p["plans"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let single_plan = plans.len() <= 1;
    let mut rows = Vec::new();
    let mut counted = BTreeSet::new();
    for d in p["draw"].as_array().into_iter().flatten() {
        let lbl = match sv(d, "label") { "" => "?", s => s };
        counted.insert(lbl.to_owned());
        let lpct = fnum(d, "remaining_pct");
        let ppct = fnum(d, "pool_pct").or(if single_plan { lpct } else { None });
        let reset_h = fnum(d, "reset_at").map(|at| ((at - now) / 3600.0).max(0.0)).or_else(|| fnum(d, "hours_to_reset"));
        let det = details.get(lbl).copied().flatten();
        let mkey = member_labels.and_then(|m| m.get(lbl)).and_then(Value::as_str).or_else(|| det.and_then(|a| a.get("member_key")).and_then(Value::as_str));
        rows.push(json!({"label": lbl, "member_key": mkey, "left_pct": lpct, "size": fnum(d, "size"), "pool_pct": ppct, "reset_h": reset_h, "use_pct_per_h": fnum(d, "use_pct_per_h"), "why": Value::Null}));
    }
    for u in p["undrawn"].as_array().into_iter().flatten() {
        let lbl = match sv(u, "label") { "" => "?", s => s };
        counted.insert(lbl.to_owned());
        let why = match sv(u, "why") { "" => "not drawn", s => s };
        let det = details.get(lbl).copied().flatten();
        let rw = rw_accounts.get(lbl).copied().flatten();
        let fa = fold_accounts.get(lbl).copied().flatten();
        let is_aged = det.is_some_and(|a| a.get("aged").is_some_and(Value::is_object));
        let usable = !is_aged && !fold_out.contains(lbl);
        let reset_at = if usable {
            fnum(u, "reset_at")
                .or_else(|| rw.and_then(|a| fnum(a, "reset_at")))
                .or_else(|| fold_next_at.filter(|_| fold_next_refills.contains_key(lbl)))
                .or_else(|| fa.and_then(|a| fnum(a, "next_reset_at")))
                .or_else(|| {
                    det.and_then(|a| a.get("meters").and_then(Value::as_array)).and_then(|ms| {
                        ms.iter().find(|m| m.get("primary").and_then(Value::as_bool) == Some(true))
                            .and_then(|m| fnum(m, "reset_at"))
                            .or_else(|| ms.iter().find_map(|m| fnum(m, "reset_at")))
                    })
                })
        } else {
            None
        };
        let reset_h = reset_at.filter(|at| *at >= now).map(|at| ((at - now) / 3600.0).max(0.0))
            .or_else(|| usable.then(|| fnum(u, "hours_to_reset").filter(|h| *h >= 0.0)).flatten());
        let size = fnum(u, "size").or_else(|| rw.and_then(|a| fnum(a, "size")));
        let lpct = if usable {
            fnum(u, "left_pct")
                .or_else(|| rw.and_then(|a| fnum(a, "used_pct")).map(|used| (100.0 - used).clamp(0.0, 100.0)))
                .or_else(|| fa.and_then(|a| fnum(a, "left_pct")))
                .or_else(|| fold_next_refills.get(lbl).copied().flatten().map(|used| (100.0 - used).clamp(0.0, 100.0)))
        } else {
            None
        };
        let mkey = member_labels.and_then(|m| m.get(lbl)).and_then(Value::as_str).or_else(|| det.and_then(|a| a.get("member_key")).and_then(Value::as_str));
        let mut obj = Map::from_iter([
            ("label".into(), json!(lbl)), ("member_key".into(), json!(mkey)), ("left_pct".into(), json!(lpct)), ("size".into(), json!(size)),
            ("pool_pct".into(), json!(fnum(u, "pool_pct"))), ("reset_h".into(), json!(reset_h)), ("use_pct_per_h".into(), Value::Null), ("why".into(), json!(why)),
        ]);
        if let Some(a) = det {
            if let Some(aged) = a.get("aged").filter(|v| v.is_object()) { obj.insert("aged".into(), aged.clone()); }
            if let Some(w) = fnum(a, "weekly_used_pct") { obj.insert("weekly_used_pct".into(), json!(w)); }
        }
        rows.push(Value::Object(obj));
    }
    for m in p["members"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if counted.insert(m.to_owned()) {
            let mkey = member_labels.and_then(|ml| ml.get(m)).and_then(Value::as_str);
            rows.push(json!({"label": m, "member_key": mkey, "left_pct": Value::Null, "size": Value::Null, "pool_pct": Value::Null, "reset_h": Value::Null, "use_pct_per_h": Value::Null, "why": "counted by the pool's head; this publication lists no row for it"}));
        }
    }
    let next_reset_h = fold_next_at.filter(|at| *at >= now).map(|at| ((at - now) / 3600.0).max(0.0))
        .or_else(|| fnum(p, "next_reset_at").filter(|at| *at >= now).map(|at| ((at - now) / 3600.0).max(0.0)))
        .or_else(|| fnum(p, "next_reset_h").filter(|h| *h >= 0.0));
    let next_reset_left_pct = next_refill_left_ok.then_some(next_refill_left_sum);
    json!({"name": sv(p, "name"), "family": sv(p, "family"), "scope": sv(p, "scope"), "quota_group": p["quota_group"], "pool_id": p["pool_id"], "state": state, "act": act, "meter": p["meter"], "left_pct": left_pct, "left_floor_pct": left_floor_pct, "unread_count": fold_unread_n, "capacity_pct": capacity_pct, "actual_pct_per_h": fnum(p, "actual_pct_per_h"), "next_reset_h": next_reset_h, "next_reset_left_pct": next_reset_left_pct, "says": says, "accounts": p.get("accounts").and_then(Value::as_u64), "draw": rows})
}

fn read_quota_pools(store: &BackingStore, now: f64, sources: &mut Vec<SourceReport>) -> (&'static str, Option<String>, Vec<Value>, Option<i64>) {
    let ep_path = store.global_path(".state/even-pace.json");
    match opt_doc(store, &ep_path) {
        Ok(Some((ep_doc, ep_bytes))) => {
            sources.push(SourceReport::ready("even-pace", &ep_path, true, ep_bytes));
            let raw_pools = ep_doc["pools"].as_array().map_or(&[][..], Vec::as_slice);
            let mut pools: Vec<Value> = raw_pools.iter().map(|p| project_even_pace_pool(p, now)).collect();
            pools.sort_by_key(|r| (sv(r, "scope") != "shared", sv(r, "state") == "UNKNOWN"));
            let published_at = fnum(&ep_doc, "ts").or_else(|| raw_pools.iter().find_map(|p| fnum(p, "ts")));
            return ("ok", None, pools, published_at.map(|ts| (now - ts).max(0.0) as i64));
        }
        Err(e) => {
            let why = format!("even-pace.json {e}");
            sources.push(SourceReport::unknown("even-pace", &ep_path, true, why.clone()));
            return ("unread", Some(why), Vec::new(), None);
        }
        Ok(None) => {}
    }
    let (mut pools, mut age_s) = (Vec::new(), None);
    if let Some(upath) = store.user_cache_fleet().map(|d| d.join("usage-reader.json")) {
        match opt_doc(store, &upath) {
            Ok(Some((udoc, ubytes))) => {
                sources.push(SourceReport::ready("usage-reader", &upath, true, ubytes));
                age_s = fnum(&udoc, "tick_at").map(|ts| (now - ts).max(0.0) as i64);
                let (mut draw, mut left_sum, mut left_n) = (Vec::new(), 0.0f64, 0usize);
                for (a, v) in udoc["accounts"].as_object().into_iter().flatten() {
                    let gauge = pick_primary_gauge(v);
                    let left = gauge.and_then(|x| fnum(x, "utilization")).map(|u| ((1.0 - u) * 100.0).clamp(0.0, 100.0));
                    let reset_h = gauge.and_then(|x| fnum(x, "reset")).map(|at| ((at - now) / 3600.0).max(0.0));
                    let err_why = sv(v, "error");
                    if let Some(l) = left { left_sum += l; left_n += 1; }
                    draw.push(json!({"label": mask_identity(a), "left_pct": left, "pool_pct": left, "reset_h": reset_h, "why": if err_why.is_empty() { Value::Null } else { json!(err_why) }}));
                }
                if !draw.is_empty() {
                    let (pool_left, pool_state, pool_act) = if left_n == 0 {
                        (Value::Null, "UNKNOWN", Value::Null)
                    } else {
                        let avg = ((left_sum / left_n as f64) * 10.0).round() / 10.0;
                        if avg <= 0.0 { (json!(0.0), "SPENT", json!("spent")) } else { (json!(avg), "ON PACE", Value::Null) }
                    };
                    pools.push(json!({"name": "accounts", "family": "fleet", "scope": "shared", "state": pool_state, "act": pool_act, "left_pct": pool_left, "accounts": draw.len(), "draw": draw}));
                }
            }
            Err(e) => {
                let why = format!("usage-reader.json {e}");
                sources.push(SourceReport::unknown("usage-reader", &upath, true, why.clone()));
                return ("unread", Some(why), Vec::new(), None);
            }
            Ok(None) => {}
        }
    }
    ("ok", None, pools, age_s)
}

fn read_quota_declared(store: &BackingStore, now: f64) -> Value {
    let path = store.global_path(".state/burn-declarations.json");
    match opt_doc(store, &path) {
        Ok(None) => json!({"state": "ok", "rows": []}),
        Err(e) => json!({"state": "unread", "why": format!("burn-declarations.json {e}")}),
        Ok(Some((doc, _))) => {
            let Some(fams) = doc.get("families").and_then(Value::as_object) else {
                return json!({"state": "unread", "why": "burn-declarations.json holds no families map"});
            };
            let mut rows: Vec<(bool, String, Value)> = fams.iter().filter_map(|(family, rec)| {
                if !rec.is_object() { return None; }
                let until = fnum(rec, "until");
                let live = until.is_some_and(|u| u > now);
                let colour = match sv(rec, "colour") { "" => "?", c => c };
                let row = json!({"family": family, "colour": colour, "why": sv(rec, "why"), "until": until, "declared_at": rec.get("declared_at").cloned().unwrap_or(Value::Null), "live": live, "by_door": rec.get("lighten").and_then(Value::as_bool).unwrap_or(false)});
                Some((!live, family.clone(), row))
            }).collect();
            rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            json!({"state": "ok", "rows": rows.into_iter().map(|(_, _, r)| r).collect::<Vec<_>>()})
        }
    }
}

pub(crate) fn read_quota_precompute(store: &BackingStore) -> Value {
    let path = store.global_path(".state/precompute.json");
    match opt_doc(store, &path) {
        Ok(None) => json!({"state": "unread", "why": "precompute.json absent: fleetd's precompute refresher has written no state yet"}),
        Err(e) => json!({"state": "unread", "why": format!("precompute.json {e}")}),
        Ok(Some((doc, _))) => {
            if !doc.is_object() { return json!({"state": "unread", "why": "precompute.json holds no state object"}); }
            let accounts = doc.get("accounts").and_then(Value::as_object);
            let launches = doc.get("launches").and_then(Value::as_object);
            let mut homes = BTreeSet::new();
            if let Some(m) = accounts { homes.extend(m.keys().cloned()); }
            if let Some(m) = launches { homes.extend(m.keys().cloned()); }
            for h in doc["covered"].as_array().into_iter().flatten().filter_map(Value::as_str) { homes.insert(h.to_owned()); }
            let rows: Vec<Value> = homes.into_iter().map(|home| {
                let acct = accounts.and_then(|m| m.get(&home)).and_then(Value::as_object);
                let launch = launches.and_then(|m| m.get(&home)).and_then(Value::as_object);
                let account = acct.and_then(|a| a.get("email")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(mask_identity);
                let mode = acct.and_then(|a| a.get("mode")).and_then(Value::as_str);
                let seats: Vec<Value> = launch.and_then(|l| l.get("seat")).and_then(Value::as_str).filter(|s| !s.is_empty()).map_or_else(Vec::new, |s| vec![json!(s)]);
                let proxy = acct.and_then(|a| a.get("proxy")).and_then(Value::as_bool).unwrap_or(false) || launch.and_then(|l| l.get("proxy")).and_then(Value::as_bool).unwrap_or(false);
                let borrowed_from = acct.and_then(|a| a.get("borrowed_from")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(mask_identity);
                let natural = acct.and_then(|a| a.get("natural")).filter(|v| v.is_object()).cloned().unwrap_or(Value::Null);
                let checked_at = acct.and_then(|a| a.get("checked_at")).and_then(Value::as_f64);
                let error = acct.and_then(|a| a.get("error")).and_then(Value::as_str).filter(|s| !s.is_empty());
                json!({"home": home, "account": account, "mode": mode, "seats": seats, "proxy": proxy, "borrowed_from": borrowed_from, "natural": natural, "checked_at": checked_at, "error": error})
            }).collect();
            let last_run = doc.get("last_run").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
            json!({"state": "ok", "rows": rows, "last_run": last_run})
        }
    }
}

/// Read `.state/codex-pool-budget.json` into the `reset_inventory` map `pages_ops_supply::quota_resets_cell` expects.
/// Indexes each row by its full `codex_member_id(account+user)` key AND, when `account_id` is unique across rows
/// (personal plans whose `even-pace.json` `member_key` omits `user_id`), by its account-only digest too.
fn read_codex_reset_inventory(store: &BackingStore, sources: &mut Vec<SourceReport>) -> Option<Value> {
    let path = store.global_path(".state/codex-pool-budget.json");
    match opt_doc(store, &path) {
        Ok(None) => None,
        Err(e) => {
            let why = format!("codex-pool-budget.json {e}");
            sources.push(SourceReport::unknown("codex reset inventory", &path, true, why.clone()));
            Some(json!({"state": "unread", "why": why}))
        }
        Ok(Some((doc, bytes))) => {
            sources.push(SourceReport::ready("codex reset inventory", &path, true, bytes));
            let raw_rows = doc.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            let mut acct_counts: BTreeMap<&str, usize> = BTreeMap::new();
            for r in raw_rows.iter().filter_map(Value::as_object) {
                if let Some(aid) = r.get("account_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    *acct_counts.entry(aid).or_default() += 1;
                }
            }
            let mut rows = Map::new();
            for r in raw_rows.iter().filter_map(Value::as_object) {
                let Some(avail) = r.get("reset_credits").and_then(|rc| rc.get("available")).and_then(Value::as_u64) else {
                    continue;
                };
                let entry = json!({"balance": {"available": avail}});
                rows.insert(crate::owner_reads::codex_member_id(r), entry.clone());
                if let Some(aid) = r.get("account_id").and_then(Value::as_str).filter(|s| !s.is_empty() && acct_counts.get(*s) == Some(&1)) {
                    let mut acct_only = Map::new();
                    acct_only.insert("account_id".into(), Value::String(aid.to_owned()));
                    rows.insert(crate::owner_reads::codex_member_id(&acct_only), entry);
                }
            }
            Some(json!({"state": "ok", "rows": rows}))
        }
    }
}

pub(crate) const NO_ACCOUNTS_YET: &str = "no accounts yet — the accounts probe writes accounts.json once it has read the seats";

fn read_quota(store: &BackingStore, path: PathBuf) -> PageData {
    match read_json_document(&path, store.limits().max_json_document_bytes) {
        Ok((doc, bytes)) if doc.get("pools").is_some() || doc.get("accounts").is_some_and(Value::is_array) => {
            ready_doc("accounts", &path, bytes, doc)
        }
        Ok((doc, bytes)) => {
            let now = now_unix_f64();
            let (mut rows, mut monthly) = (Vec::new(), 0.0f64);
            for (id, v) in doc["accounts"].as_object().into_iter().flatten() {
                let mut obj = v.as_object().cloned().unwrap_or_default();
                obj.entry("id").or_insert_with(|| json!(id));
                let price = obj.get("price_month").and_then(|p| p.as_f64().or_else(|| p.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0.0);
                monthly += price * obj.get("count").and_then(Value::as_f64).unwrap_or(1.0);
                rows.push(Value::Object(obj));
            }
            let mut sources = vec![SourceReport::ready("accounts", &path, true, bytes)];
            let (pool_state, pool_why, pools, age_s) = read_quota_pools(store, now, &mut sources);
            let reset_inv = read_codex_reset_inventory(store, &mut sources);
            let mut out = Map::new();
            out.insert("state".into(), json!(pool_state));
            if let Some(why) = pool_why { out.insert("why".into(), json!(why)); }
            if let Some(age) = age_s { out.insert("age_s".into(), json!(age)); }
            out.insert("pools".into(), Value::Array(pools));
            if let Some(inv) = reset_inv { out.insert("reset_inventory".into(), inv); }
            out.insert("accounts".into(), json!({"state": "ok", "rows": rows, "monthly": monthly}));
            out.insert("declared".into(), read_quota_declared(store, now));
            out.insert("precompute".into(), read_quota_precompute(store));
            let mut facts = Map::new();
            facts.insert("document".into(), Value::Object(out));
            PageData::ready(sources, facts)
        }
        Err(e) => {
            // No accounts file on a fresh install is not an empty page: the pools, declared and
            // precompute sections do not depend on it, so they still render (README hole 5).
            if !matches!(e, ReadError::NotFound) { return unknown_doc("accounts", &path, &e); }
            let now = now_unix_f64();
            let mut sources = vec![SourceReport::unknown("accounts", &path, true, NO_ACCOUNTS_YET)];
            let (pool_state, pool_why, pools, age_s) = read_quota_pools(store, now, &mut sources);
            let reset_inv = read_codex_reset_inventory(store, &mut sources);
            let mut out = Map::new();
            out.insert("state".into(), json!(pool_state));
            if let Some(why) = pool_why { out.insert("why".into(), json!(why)); }
            if let Some(age) = age_s { out.insert("age_s".into(), json!(age)); }
            out.insert("pools".into(), Value::Array(pools));
            if let Some(inv) = reset_inv { out.insert("reset_inventory".into(), inv); }
            out.insert("accounts".into(), json!({"state": "missing", "why": NO_ACCOUNTS_YET, "rows": [], "monthly": 0}));
            out.insert("declared".into(), read_quota_declared(store, now));
            out.insert("precompute".into(), read_quota_precompute(store));
            let mut facts = Map::new();
            facts.insert("document".into(), Value::Object(out));
            PageData::ready(sources, facts)
        }
    }
}

fn seat_cwd(v: &Value) -> &str {
    let cwd = sv(v, "cwd").trim();
    if cwd.is_empty() { sv(v, "worktree").trim() } else { cwd }
}

/// The transcript size behind a seat record's config_home + session, if readable: the same
/// config_home/projects walk find_loop_transcript does. Feeds the /sessions Size cell (the walk receipt
/// found "?" on every row because seats/*.json and harness-sessions/*.json carry no size fields).
fn transcript_size(store: &BackingStore, rec: &Value, session: &str) -> Option<u64> {
    // A packed file's size on disk is not the session's.
    let path = find_loop_transcript(store, rec, session).filter(|p| !fleetd_infra::transcript::is_packed(p))?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_file() { Some(meta.len()) } else { None }
}

fn read_sessions(store: &BackingStore, primary: PathBuf) -> PageData {
    let mut data = doc_or(store, "session catalog", primary, |p| {
        let (mut by_id, mut bytes, mut seat_meta) = (BTreeMap::new(), 0u64, BTreeMap::<String, (String, String, String)>::new());
        let (hdir, sdir) = (store.root().join("harness-sessions"), store.root().join("seats"));
        // A catalog is empty only where neither folder holds a record: absent or listing none. One that does not
        // read, or records that name no session, stay unknown.
        let none = |dir: &Path| match read_dir_vals(store, dir) { Ok((items, _)) => items.is_empty(), Err(e) => matches!(e, ReadError::NotFound) };
        let nothing_yet = none(&sdir) && none(&hdir);
        if let Ok((items, b)) = read_dir_vals(store, &sdir) {
            bytes += b;
            for (stem, r) in items {
                let seat = if sv(&r, "seat").is_empty() { stem.as_str() } else { sv(&r, "seat") };
                let (project, harness, cwd) = (sv(&r, "project"), sv(&r, "harness"), seat_cwd(&r));
                let meta = (project.to_owned(), harness.to_owned(), cwd.to_owned());
                if stem.as_str() != seat { seat_meta.entry(stem.clone()).or_insert_with(|| meta.clone()); }
                seat_meta.insert(seat.to_owned(), meta);
                let sid = sv(&r, "session");
                if !sid.is_empty() {
                    let mut row = json!({"id": sid, "title": seat, "project": project, "harness": harness, "cwd": cwd, "updated_at": r["updated"]});
                    if let Some(size) = transcript_size(store, &r, sid) { row["size_bytes"] = json!(size); }
                    by_id.insert(sid.to_owned(), row);
                }
            }
        }
        if let Ok((items, b)) = read_dir_vals(store, &hdir) {
            bytes += b;
            for (_, r) in items {
                let sid = sv(&r, "session");
                if sid.is_empty() || by_id.contains_key(sid) { continue; }
                let (seat, meta) = (sv(&r, "seat"), seat_meta.get(sv(&r, "seat")));
                let project = match sv(&r, "project") { "" => meta.map_or("", |m| m.0.as_str()), v => v };
                let seat_harness = meta.map_or("", |m| m.1.as_str());
                let harness = match sv(&r, "harness") { "" if !seat_harness.is_empty() => seat_harness, "" => "harness", v => v };
                let cwd = match seat_cwd(&r) { "" => meta.map_or("", |m| m.2.as_str()), v => v };
                let mut row = json!({"id": sid, "title": seat, "project": project, "harness": harness, "cwd": cwd, "updated_at": r["at"]});
                // The harness record carries no config_home; a seat record for the same seat does.
                if let Some(size) = transcript_size(store, &r, sid) {
                    row["size_bytes"] = json!(size);
                }
                by_id.insert(sid.to_owned(), row);
            }
        }
        if by_id.is_empty() && !nothing_yet { unknown_doc("session catalog", p, &ReadError::NotFound) }
        else {
            let mut rows: Vec<Value> = by_id.into_values().collect();
            let row_ts = |r: &Value| match r.get("updated_at").or_else(|| r.get("updated")).or_else(|| r.get("ts")) {
                Some(Value::Number(n)) => n.as_f64(),
                Some(Value::String(s)) if !s.trim().is_empty() => s.trim().parse::<f64>().ok()
                    .or_else(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(s.trim()).map(fleetd_infra::time::UtcTimestamp::as_unix_f64)),
                _ => None,
            };
            rows.sort_by(|a, b| match (row_ts(a), row_ts(b)) {
                (Some(ta), Some(tb)) => tb.total_cmp(&ta),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }.then_with(|| sv(a, "id").cmp(sv(b, "id"))));
            ready_doc("session catalog", if hdir.is_dir() { &hdir } else { &sdir }, bytes, json!({"state": "ok", "sessions": rows}))
        }
    });
    // Classify once per catalog refresh, not per query. Keep every row for ?synthetic=1
    // and carry only the flag, never the estate's settings, into the cached document.
    if let Some(doc) = data.facts.get_mut("document") {
        let rows = if doc.is_array() { Some(doc) } else if doc.get("sessions").is_some_and(Value::is_array) {
            doc.get_mut("sessions")
        } else {
            doc.get_mut("rows")
        };
        if let Some(rows) = rows.and_then(Value::as_array_mut) {
            const KEY: &str = "sessions.synthetic_title_prefixes";
            let settings = EstateSettings::read(store).ok();
            let prefixes = settings.as_ref().and_then(|s| s.get(KEY)).and_then(Value::as_array)
                .or_else(|| SHIPPED_FLEET["keys"][KEY]["default"].as_array());
            let prefixes: Vec<_> = prefixes.into_iter().flatten().filter_map(Value::as_str).filter(|p| !p.is_empty()).collect();
            for row in rows {
                if prefixes.iter().any(|p| sv(row, "title").starts_with(*p)) {
                    row["synthetic"] = Value::Bool(true);
                }
            }
        }
    }
    data
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn expert_commit_drift(v: &Value) -> Option<u64> {
    if let Some(n) = v.get("drift").and_then(Value::as_u64) {
        return Some(n);
    }
    let (repo_raw, base_raw) = match (sv(v, "repo").trim(), sv(v, "built_at_commit").trim()) {
        (r, b) if !r.is_empty() && is_hex40(b) => (r, b),
        _ => (sv(v, "drift_repo").trim(), sv(v, "drift_tip").trim()),
    };
    if repo_raw.is_empty() || !is_hex40(base_raw) {
        return None;
    }
    let repo = Path::new(repo_raw);
    if !repo.is_absolute() || !repo.is_dir() {
        return None;
    }
    let base = base_raw.to_ascii_lowercase();
    let head = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, "HEAD")?;
    if head == base {
        return Some(0);
    }
    fleetd_infra::revlist_cache::count_one_way(repo, &base, &head, || {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(repo)
            .args(fleetd_infra::child::QUIET_GIT)
            .args(["rev-list", "--count", &format!("{base}..{head}")]);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(&k);
            }
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0");
        let got = fleetd_infra::child::capped(&mut cmd, None, std::time::Duration::from_secs(2), 4096)
            .map_err(|_| "git rev-list failed".to_owned())?;
        if !got.ok() {
            // A base commit absent from the repo: git exits 128 "fatal: Invalid revision range <base>..<head>". The
            // error text carries that phrase so revlist_cache holds this permanent failure (never a timeout).
            if got.err_text().contains("Invalid revision range") {
                return Err("git rev-list: fatal: Invalid revision range".to_owned());
            }
            return Err("git rev-list failed".to_owned());
        }
        got.out_text().trim().parse::<u64>().map_err(|_| "git rev-list printed no count".to_owned())
    })
    .ok()
}

/// The fields of a registry row that the Experts page uses.
#[derive(serde::Deserialize, serde::Serialize)]
struct ExpertRow { retired: Option<Value>, library: Option<Value>, state: Option<Value>, last_used: Option<Value>, last_refreshed: Option<Value>, topic: Option<Value>, domain: Option<Value>, seat: Option<Value>, harness: Option<Value>, family: Option<Value>, registered: Option<Value>, drift: Option<Value>, repo: Option<Value>, built_at_commit: Option<Value>, drift_repo: Option<Value>, drift_tip: Option<Value> }

/// The writer (fleetd-seats experts) stamps each build's seed tasks and rows whole into its row, so the registry grows by
/// megabytes in a day and no byte bound on the file holds. It is read as a stream that keeps [`ExpertRow`] and skips the
/// rest: what is held grows with the number of experts only.
fn read_expert_registry(path: &Path) -> Result<(std::collections::BTreeMap<String, Value>, u64), ReadError> {
    let io = |e: std::io::Error| if e.kind() == std::io::ErrorKind::NotFound { ReadError::NotFound } else { ReadError::Io(e.to_string()) };
    let file = open_read(path).map_err(io)?;
    let bytes = file.metadata().map_err(io)?.len();
    let rows: std::collections::BTreeMap<String, ExpertRow> = serde_json::from_reader(std::io::BufReader::new(file)).map_err(|e| ReadError::Shape(e.to_string()))?;
    let rows = rows.into_iter().map(|(sid, row)| Ok((sid, serde_json::to_value(row).map_err(|e| ReadError::Shape(e.to_string()))?))).collect::<Result<_, ReadError>>()?;
    Ok((rows, bytes))
}

pub(crate) fn read_experts(store: &BackingStore, dir: &Path) -> PageData {
    match read_dir_vals(store, dir) {
        Ok((rows, bytes)) => return ready_fact("experts", dir, bytes, "records", Value::Array(rows.into_iter().map(|(_, v)| v).collect())),
        Err(ReadError::NotFound) => {}
        Err(e) => return unknown_fact("experts", dir, &e, "records"),
    }
    let path = store.global_path("session-experts.json");
    match read_expert_registry(&path) {
        Ok((table, bytes)) => {
            let mut rows: Vec<(bool, bool, String, String, Value)> = table
                .iter()
                .filter(|(_, v)| {
                    !matches!(v.get("retired"), Some(Value::Bool(true)))
                        && !v.get("retired").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                })
                .map(|(sid, v)| {
                    let is_lib = v.get("library").and_then(Value::as_bool).unwrap_or_else(|| !sv(v, "topic").is_empty());
                    let state = if sv(v, "state").is_empty() { "warm" } else { sv(v, "state") };
                    let last = sv2(v, "last_used", "last_refreshed");
                    let topic = sv2(v, "topic", "domain");
                    let mut row = json!({
                        "sid": sid, "topic": topic, "domain": sv(v, "domain"), "seat": sv(v, "seat"),
                        "state": state, "family": sv2(v, "harness", "family"),
                        "built_at": sv(v, "registered"), "last_used": last, "library": is_lib,
                    });
                    if let Some(drift) = expert_commit_drift(v) {
                        if let Some(obj) = row.as_object_mut() {
                            obj.insert("drift".into(), json!(drift));
                        }
                    }
                    (is_lib, state == "warm", last.to_owned(), topic.trim().to_ascii_lowercase(), row)
                })
                .collect();
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.cmp(&a.2)));
            let mut seen = std::collections::BTreeSet::new();
            let records = rows
                .into_iter()
                .map(|(_, _, _, norm, mut row)| {
                    let is_current = norm.is_empty() || seen.insert(norm);
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert("current".into(), Value::Bool(is_current));
                    }
                    row
                })
                .collect();
            ready_fact("experts", &path, bytes, "records", Value::Array(records))
        }
        Err(e) => unknown_fact("experts", dir, &e, "records"),
    }
}

fn fire_pid_alive(v: &Value) -> Option<u32> {
    let pid = v.as_u64().and_then(|n| u32::try_from(n).ok()).or_else(|| v.as_str().and_then(|s| s.trim().parse::<u32>().ok())).filter(|&p| p > 0)?;
    Path::new("/proc").join(pid.to_string()).is_dir().then_some(pid)
}

fn fire_step_held(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = open_read(path).ok()?;
    if !matches!(fleetd_infra::fs::exclusive_lock_is_held(&file), Ok(true)) { return None; }
    let mut bytes = Vec::new();
    let _ = file.take(200).read_to_end(&mut bytes);
    let who = String::from_utf8_lossy(&bytes).trim().to_owned();
    Some(if who.is_empty() { "a process".into() } else { who })
}

fn fire_active_stops(store: &BackingStore, fire_dir: &Path) -> (Vec<Value>, u64) {
    // fail-open-allow: a folder that is gone holds no file; the ledger below still names every stop it held.
    let mut files: Vec<PathBuf> = fs::read_dir(fire_dir.join("stops/active")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json")).collect();
    files.sort();
    let (mut out, mut bytes) = (Vec::new(), 0u64);
    for fp in files.into_iter().take(store.limits().max_directory_records) {
        let stem = fp.file_stem().and_then(|s| s.to_str()).unwrap_or("?").to_owned();
        match read_json_document(&fp, store.limits().max_json_document_bytes) {
            Ok((Value::Object(map), b)) => { bytes += b; out.push(Value::Object(map)); }
            other => {
                if let Ok((_, b)) = other { bytes += b; }
                out.push(json!({"id": stem, "scope": "all", "target": Value::Null, "by": "?", "why": "an unreadable stop file holds everything", "at": Value::Null}));
            }
        }
    }
    // A stop whose file is gone stands while the ledger holds it, as Fire's own jobs read it.
    // fail-open-allow: a fire home that never placed a stop has no ledger.
    if let Ok(rows) = fleetd_infra::fs::read_regular(&fire_dir.join("stops/ledger.jsonl")) {
        bytes += rows.len() as u64;
        for stop in fleetd_infra::fire_stops::standing(&rows).into_iter().map(Value::Object) {
            if out.iter().all(|s| s["id"] != stop["id"]) { out.push(stop); }
        }
    }
    (out, bytes)
}

fn fire_covering_stop<'a>(tid: &str, stops: &'a [Value], parents: &BTreeMap<String, Option<String>>) -> Option<&'a str> {
    if let Some(s) = stops.iter().find(|s| sv(s, "scope") == "one" && sv(s, "target") == tid) { return Some(sv(s, "id")); }
    if stops.iter().any(|s| sv(s, "scope") == "tree") {
        let (mut chain, mut seen, mut cur) = (vec![tid.to_owned()], BTreeSet::new(), parents.get(tid).and_then(Option::as_deref));
        while let Some(p) = cur {
            if !seen.insert(p) { break; }
            chain.push(p.to_owned());
            cur = parents.get(p).and_then(Option::as_deref);
        }
        if let Some(s) = stops.iter().find(|s| sv(s, "scope") == "tree" && !sv(s, "target").is_empty() && chain.iter().any(|x| x == sv(s, "target"))) { return Some(sv(s, "id")); }
    }
    stops.iter().find(|s| sv(s, "scope") == "all").map(|s| sv(s, "id"))
}

fn fire_format_line(rec: &Value, held: Option<&str>, stopped_by: Option<&str>) -> String {
    let (tid, state) = (sv(rec, "id"), sv(rec, "state"));
    if state == "unreadable" { return format!("{tid}  UNREADABLE record"); }
    let num = |outer: &str, key: &str| match rec.get(outer).and_then(|m| m.get(key)) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => "0".into(),
    };
    let role_s = match sv(rec, "role") { "" => String::new(), r => format!(" ({r})") };
    let login = match sv(rec, "login") { "" => "-", s => s };
    let mut line = format!(
        "{tid}  {state:<9} {:<11}{role_s} evoked by {}; login {}:{login}; {}; tokens {}/{} requests {}/{}",
        sv(rec, "competency"), sv(rec, "evoked_by"), sv(rec, "host"), sv(rec, "model"),
        num("spent", "tokens"), num("budget", "tokens"), num("spent", "requests"), num("budget", "requests")
    );
    let waits: Vec<String> = rec["pending"].as_array().into_iter().flatten()
        .filter(|p| p.get("resolved").and_then(Value::as_bool) != Some(true))
        .map(|p| {
            let fol = p.get("follower_pid").filter(|v| !v.is_null() && v.as_bool() != Some(false)).map_or_else(String::new, |pid| {
                let st = if fire_pid_alive(pid).is_some() { "alive" } else { "gone" };
                let ps = pid.as_str().map_or_else(|| pid.to_string(), str::to_owned);
                format!(" (follower pid {ps} {st})")
            });
            format!("{} {}{fol}", sv(p, "kind"), sv(p, "key"))
        }).collect();
    if !waits.is_empty() { line.push_str("; waits on "); line.push_str(&waits.join(", ")); }
    if let Some(who) = held { line.push_str("; RUNNING in "); line.push_str(who); }
    if let Some(sid) = stopped_by { line.push_str("; STOPPED by "); line.push_str(sid); }
    line
}

/// How many cures of red landings the page reads: some two days of them.
const FIRE_CURES_READ: usize = 60;

/// The newest cures of red landings (`land-*`, resident.rs `land_reds`): when each began, its lane, and how it ended. They
/// are read apart: a day's hundreds of sorted chat rows would push every one of them out of the newest trajectories.
fn fire_cures(store: &BackingStore, mut dirs: Vec<(u64, PathBuf)>) -> (Vec<Value>, u64) {
    dirs.sort_by(|a, b| b.cmp(a));
    let (mut rows, mut bytes) = (Vec::new(), 0u64);
    for (_, dir) in dirs.into_iter().take(FIRE_CURES_READ) {
        let Ok(Some((log, b))) = opt_jsonl(store, &dir.join("log.jsonl")) else { continue };
        bytes += b;
        let goal = log.first().map_or("", |e| sv(&e["payload"], "goal"));
        let lane = goal.split_once(" for lane ").and_then(|(_, rest)| rest.split(" at tip ").next()).unwrap_or_default();
        let end = log.iter().rev().find(|e| matches!(sv(e, "kind"), "cure_red" | "cure_no" | "cure_unready"));
        let state = match end.map_or("", |e| sv(e, "kind")) {
            "cure_red" => "patch proven",
            "cure_no" => "no patch",
            "cure_unready" => "could not run",
            _ => "no answer yet",
        };
        let at = log.first().and_then(|e| e["ts"].as_i64()).and_then(|s| fleetd_infra::time::UtcTimestamp::from_unix_parts(s, 0)).map(|t| t.format_utc_seconds());
        rows.push(json!({
            "id": dir.file_name().and_then(|n| n.to_str()), "at": at, "lane": lane, "state": state,
            "job": end.map(|e| sv(&e["payload"], "job")), "why": end.map(|e| sv(&e["payload"], "why")),
        }));
    }
    rows.sort_by(|a, b| sv(b, "at").cmp(sv(a, "at")));
    (rows, bytes)
}

fn read_fire(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "fire record", primary, |p| {
        let fire_dir = store.global_path("fire");
        let (traj_dir, adm) = (fire_dir.join("traj"), fire_dir.join("admissions.jsonl"));
        let (stops, mut bytes) = fire_active_stops(store, &fire_dir);
        let mut alive = Vec::new();
        let (mut total, mut cures) = (0, Vec::new());
        let traj_ids = if let Ok(entries) = fs::read_dir(&traj_dir) {
            let mut raw_dirs: Vec<(String, PathBuf)> = entries.flatten().filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                (!name.starts_with('.')).then(|| (name, e.path()))
            }).collect();
            total = raw_dirs.len();
            let read;
            (cures, read) = fire_cures(store, raw_dirs.iter().filter(|(n, _)| n.starts_with("land-")).map(|(_, p)| (mtime_s(p), p.clone())).collect());
            bytes += read;
            let cap = store.limits().max_directory_records.min(256);
            if raw_dirs.len() > cap {
                let mut scored: Vec<(u64, String, PathBuf)> = raw_dirs.into_iter().map(|(n, ep)| (mtime_s(&ep), n, ep)).collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                let mut picked: Vec<(String, PathBuf)> = scored.into_iter().take(cap).map(|(_, n, ep)| (n, ep)).collect();
                picked.sort_by(|a, b| a.0.cmp(&b.0));
                picked
            } else {
                raw_dirs.sort_by(|a, b| a.0.cmp(&b.0));
                raw_dirs
            }
        } else { Vec::new() };
        if !traj_ids.is_empty() {
            let (mut recs, mut held_map, mut parents) = (Vec::with_capacity(traj_ids.len()), BTreeMap::new(), BTreeMap::new());
            for (tid, tdir) in &traj_ids {
                if let Some(who) = fire_step_held(&tdir.join("step.lock")) {
                    alive.push(Value::String(format!("step of {tid}: {who}")));
                    held_map.insert(tid.clone(), who);
                }
                let rec = match opt_doc(store, &tdir.join("record.json")) {
                    Ok(Some((Value::Object(mut m), b))) => { bytes += b; m.entry("id".to_owned()).or_insert_with(|| Value::String(tid.clone())); Value::Object(m) }
                    _ => json!({"id": tid, "state": "unreadable"}),
                };
                let rid = sv(&rec, "id").to_owned();
                parents.insert(rid.clone(), rec.get("parent").and_then(Value::as_str).map(str::to_owned));
                for item in rec["pending"].as_array().into_iter().flatten() {
                    if let Some(pid) = item.get("follower_pid").and_then(fire_pid_alive) {
                        let (kind, key) = (sv(item, "kind"), sv(item, "key"));
                        alive.push(Value::String(if kind == "child" { format!("stepper of {key}, started by {rid}: pid {pid}") } else { format!("follower of {rid} for {kind} {key}: pid {pid}") }));
                    }
                }
                recs.push(rec);
            }
            let rows: Vec<Value> = recs.iter().map(|rec| {
                let tid = sv(rec, "id");
                let line = fire_format_line(rec, held_map.get(tid).map(String::as_str), fire_covering_stop(tid, &stops, &parents));
                json!({"id": tid, "state": sv(rec, "state"), "line": line})
            }).collect();
            return ready_doc("fire record", &traj_dir, bytes, json!({"home": fire_dir.display().to_string(), "total": total, "cures": cures, "rows": rows, "alive": alive, "stops": stops}));
        }
        match opt_jsonl(store, &adm) {
            Ok(Some((raw, b))) => {
                bytes += b;
                let rows: Vec<Value> = raw.into_iter().map(|r| {
                    let st = if r["go"].as_bool() == Some(true) { "active" } else { "declined" };
                    json!({"id": sv2(&r, "trajectory", "id"), "state": st, "line": format!("{} {} ({})", sv(&r, "what"), sv(&r, "competency"), sv(&r, "why"))})
                }).collect();
                ready_doc("fire record", &adm, bytes, json!({"home": fire_dir.display().to_string(), "rows": rows, "alive": alive, "stops": stops}))
            }
            Ok(None) => unknown_doc("fire record", p, &ReadError::NotFound),
            Err(e) => unknown_doc("fire record", &adm, &e),
        }
    })
}

fn shipped_pieces_json() -> &'static str {
    fleetd_infra::tree_text!(include_str!("../../fleetd-release/src/shipped_pieces.json"))
}

fn shipped_pieces_fact(store: &BackingStore) -> PageData {
    let off_path = store.global_path("pieces/off.json");
    let off_names: std::collections::BTreeSet<String> = read_bounded_text(&off_path, store.limits().max_json_document_bytes)
        .ok()
        .and_then(|(raw, _)| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("pieces").and_then(Value::as_object).cloned().or_else(|| v.as_object().cloned()))
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let pieces = serde_json::from_str::<Value>(shipped_pieces_json())
        .ok()
        .and_then(|v| v.get("pieces").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    let rows: Vec<Value> = pieces
        .into_iter()
        .map(|(name, row)| {
            let kind = row.get("kind").and_then(Value::as_str).unwrap_or("optional");
            let doc = row.get("doc").and_then(Value::as_str).unwrap_or("");
            let routes: Vec<Value> = row
                .get("routes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(|s| Value::String(s.to_owned())).collect())
                .unwrap_or_default();
            let status = if off_names.contains(&name) { "off" } else { "shipped" };
            json!({ "name": name, "kind": kind, "status": status, "doc": doc, "routes": routes })
        })
        .collect();
    ready_fact("shipped pieces", &off_path, shipped_pieces_json().len() as u64, "pieces", Value::Array(rows))
}

const FEATURES_FILE_KEY: &str = "bones.goal.features_file";

/// The rows of FEATURES.md's `| Feature | Status | ... | Missing |` tables, under `## Features` where the file has that
/// heading: `group` (the section), `name`, `state`, `note` (what is still missing, the one field a visitor does not read).
fn feature_rows(text: &str) -> Vec<Value> {
    let has_features_h2 = text.lines().any(|l| l.trim() == "## Features");
    let (mut in_features, mut in_table, mut sec, mut rows) = (!has_features_h2, false, "Overview", Vec::new());
    for line in text.lines().map(str::trim) {
        if let Some(h) = line.strip_prefix("## ") {
            if has_features_h2 { in_features = h.trim() == "Features"; } else { sec = h.trim(); }
            in_table = false;
            continue;
        }
        if let Some(h) = line.strip_prefix("#### ").or_else(|| line.strip_prefix("### ")) {
            sec = h.trim();
            in_table = false;
            continue;
        }
        if !in_features || !line.starts_with('|') { in_table = false; continue; }
        let c: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        if c.len() >= 2 && c[0].eq_ignore_ascii_case("feature") && c[1].eq_ignore_ascii_case("status") {
            in_table = true;
            continue;
        }
        if !in_table || c.len() < 3 || c[0].chars().all(|x| matches!(x, '-' | ':' | ' ')) { continue; }
        let raw_miss = c.last().copied().unwrap_or("");
        let miss = if raw_miss.chars().count() <= 280 { raw_miss.to_owned() } else { format!("{} ...", raw_miss.chars().take(280).collect::<String>().trim_end()) };
        rows.push(json!({"group": sec, "name": c[0], "state": c[1], "note": miss}));
    }
    rows
}

pub(crate) fn read_features(store: &BackingStore) -> PageData {
    let mut cands: Vec<PathBuf> = Vec::new();
    let configured = opt_doc(store, &store.global_path("settings.json"))
        .ok()
        .flatten()
        .and_then(|(s, _)| s.get(FEATURES_FILE_KEY).and_then(Value::as_str).map(str::trim).map(str::to_owned))
        .filter(|s| !s.is_empty());
    let default_global = store.global_path("artifacts/fleet/runtime/FEATURES.md");
    if let Some(raw) = configured {
        let gd = store.global_dir();
        let g = gd.to_string_lossy();
        let f = gd.parent().unwrap_or(&gd).to_string_lossy();
        let expanded = raw.replace("{global}", &g).replace("{fleet}", &f);
        let p = if expanded == "~" {
            store.user_home().unwrap_or_else(|| PathBuf::from("~"))
        } else if let Some(rest) = expanded.strip_prefix("~/") {
            store.user_home().map_or_else(|| PathBuf::from(&expanded), |h| h.join(rest))
        } else {
            PathBuf::from(&expanded)
        };
        if p.is_absolute() {
            cands.push(p);
        } else {
            cands.push(store.root().join("release").join(&p));
            cands.push(store.root().join(&p));
            if let Some(dir) = default_global.parent() {
                cands.push(dir.join(&p));
            }
            if let Some(rel) = newest_release_file(&store.global_path("artifacts/fleet/releases"), &expanded) {
                cands.push(rel);
            }
        }
    }
    let primary = store.root().join("release/FEATURES.md");
    // The release tree under the global dir, not a retired front checkout. `newest_release_file` is the discovery.
    for cand in [primary, default_global] {
        if !cands.contains(&cand) {
            cands.push(cand);
        }
    }
    if let Some(rel) = newest_release_file(&store.global_path("artifacts/fleet/releases"), "FEATURES.md") {
        if !cands.contains(&rel) {
            cands.push(rel);
        }
    }
    for cand in &cands {
        match read_bounded_text(cand, store.limits().max_json_document_bytes) {
            Ok((text, bytes)) => return ready_fact("release features", cand, bytes, "features", Value::Array(feature_rows(&text))),
            Err(ReadError::NotFound) => continue,
            Err(e) => return unknown_fact("release features", cand, &e, "features"),
        }
    }
    shipped_pieces_fact(store)
}

const CONFIG_DISABLED_SUFFIX: &str = ".disabled";
const CONFIG_DEFAULT_SKILL_HOMES: &[&str] = &["~/.claude/skills", "~/.claude-homes/*/skills"];
const CONFIG_DEFAULT_HOOK_HOMES: &[&str] = &[
    "{fleet_home}/fleet-claude-home", "{fleet_home}/homes/*", "{fleet_home}/_global/seats/*/claude",
    "{fleet_home}/_global/seats/*/instances/*/claude",
];
const CONFIG_HOME_FILES: &[(&str, &str)] = &[("settings.json", "settings"), ("CLAUDE.md", "memory"), ("AGENTS.md", "memory")];

fn estate_user_home(store: &BackingStore) -> Option<PathBuf> {
    let g = store.global_dir();
    if g.file_name().and_then(|n| n.to_str()) != Some("_global") { return None; }
    let fleet = g.parent()?;
    if fleet.file_name().and_then(|n| n.to_str()) != Some(".fleet") { return None; }
    fleet.parent().map(Path::to_path_buf)
}

fn config_setting_words(settings: Option<&Value>, key: &str, defaults: &[&str]) -> Vec<String> {
    if let Some(arr) = settings.and_then(|s| s.get(key)).and_then(Value::as_array) {
        let vals: Vec<String> = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        if !vals.is_empty() { return vals; }
    }
    defaults.iter().map(|s| (*s).to_owned()).collect()
}

fn config_expand_pattern(pattern: &str, fleet_home: Option<&Path>, user_home: Option<&Path>) -> Option<String> {
    let mut s = pattern.to_owned();
    if s.contains("{fleet_home}") { s = s.replace("{fleet_home}", &fleet_home?.to_string_lossy()); }
    if s == "~" { return user_home.map(|u| u.to_string_lossy().into_owned()); }
    if let Some(rest) = s.strip_prefix("~/") { return Some(format!("{}/{rest}", user_home?.to_string_lossy().trim_end_matches('/'))); }
    Some(s)
}

fn config_expand_glob(pattern: &str, cap: usize) -> Vec<PathBuf> {
    if !pattern.contains('*') && !pattern.contains('?') { return vec![PathBuf::from(pattern)]; }
    let mut current = vec![if pattern.starts_with('/') { PathBuf::from("/") } else { PathBuf::from(".") }];
    for part in pattern.split('/').filter(|s| !s.is_empty()) {
        let mut next = Vec::new();
        if part.contains('*') || part.contains('?') {
            for base in &current {
                let Ok(rd) = fs::read_dir(base) else { continue };
                let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| (!n.starts_with('.') || part.starts_with('.')) && fleetd_infra::glob::fnmatch_case(n, part)).collect();
                names.sort();
                for name in names {
                    if next.len() >= cap { break; }
                    next.push(base.join(name));
                }
            }
        } else {
            next.extend(current.iter().map(|base| base.join(part)));
        }
        current = next;
        if current.is_empty() { break; }
    }
    current.sort();
    current
}

fn config_tilde_label(path: &Path, user_home: Option<&str>) -> String {
    let raw = path.to_string_lossy();
    match user_home.and_then(|uh| raw.strip_prefix(uh)) {
        Some(rest) => format!("~{rest}"),
        None => raw.into_owned(),
    }
}

fn read_configs(store: &BackingStore, primary: PathBuf) -> PageData {
    struct SkillRow { name: String, disabled: bool, home: String, path: String, real: String, hash: Option<String>, has_manifest: bool }
    doc_or(store, "configs", primary, |p| {
        let lim = store.limits();
        // Merged, not raw: a list kept as `{add, drop}` is no array, and read raw it was the built-in homes without a word.
        let settings = EstateSettings::read(store).ok().and_then(|s| s.doc);
        let user_home = estate_user_home(store);
        let (fleet_home, uh_str) = (user_home.as_ref().map(|h| h.join(".fleet")), user_home.as_ref().map(|u| u.to_string_lossy().into_owned()));
        let (mut bad, mut src, mut rows) = (Vec::new(), None::<PathBuf>, Vec::<SkillRow>::new());
        let mut skill_candidates: Vec<(String, PathBuf)> = vec![("skills-hub".into(), store.global_path("skills-hub")), ("skills".into(), store.global_path("skills"))];
        for pat in config_setting_words(settings.as_ref(), "console.skill_homes", CONFIG_DEFAULT_SKILL_HOMES) {
            if let Some(spelled) = config_expand_pattern(&pat, fleet_home.as_deref(), user_home.as_deref()) {
                skill_candidates.extend(config_expand_glob(&spelled, lim.max_directory_records).into_iter().map(|found| (config_tilde_label(&found, uh_str.as_deref()), found)));
            }
        }
        let mut seen_skill_homes = BTreeSet::new();
        for (home_label, dir) in skill_candidates {
            let is_link = fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink());
            if is_link && !dir.exists() {
                bad.push(json!({"path": dir.display().to_string(), "why": format!("broken symlink -> {}", fs::read_link(&dir).map_or_else(|_| String::new(), |t| t.display().to_string()))}));
                src.get_or_insert_with(|| dir.clone());
                continue;
            }
            if is_link && fs::read_link(&dir).is_ok_and(|t| t.to_string_lossy().trim_end_matches('/') == dir.to_string_lossy().trim_end_matches('/')) {
                bad.push(json!({"path": dir.display().to_string(), "why": "self-referential symlink"}));
                src.get_or_insert_with(|| dir.clone());
                continue;
            }
            if !dir.is_dir() || !seen_skill_homes.insert(fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone())) { continue; }
            src.get_or_insert_with(|| dir.clone());
            let entries = match fs::read_dir(&dir) { Ok(rd) => rd, Err(e) => { bad.push(json!({"path": dir.display().to_string(), "why": format!("unreadable: {e}")})); continue; } };
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for sp in paths.into_iter().take(lim.max_directory_records) {
                let Some(raw_name) = sp.file_name().and_then(|n| n.to_str()).filter(|n| !n.starts_with('.')) else { continue };
                if fs::symlink_metadata(&sp).is_ok_and(|m| m.file_type().is_symlink()) && !sp.exists() {
                    bad.push(json!({"path": sp.display().to_string(), "why": format!("broken skill symlink -> {}", fs::read_link(&sp).map_or_else(|_| String::new(), |t| t.display().to_string()))}));
                    continue;
                }
                if !sp.is_dir() { continue; }
                let (name, disabled) = match raw_name.strip_suffix(CONFIG_DISABLED_SUFFIX) { Some(base) if !base.is_empty() => (base.to_owned(), true), _ => (raw_name.to_owned(), false) };
                let manifest = sp.join("SKILL.md");
                let hash = read_bounded_text(&manifest, lim.max_json_document_bytes).ok().map(|(txt, _)| fleetd_infra::crypto::sha256_hex(txt.as_bytes()).chars().take(12).collect());
                rows.push(SkillRow { name, disabled, home: home_label.clone(), path: sp.display().to_string(), real: fs::canonicalize(&sp).unwrap_or_else(|_| sp.clone()).display().to_string(), hash, has_manifest: manifest.is_file() });
            }
        }
        let (mut reals_by_name, mut hashes_by_name) = (BTreeMap::<String, BTreeSet<String>>::new(), BTreeMap::<String, BTreeSet<Option<String>>>::new());
        for r in &rows { reals_by_name.entry(r.name.clone()).or_default().insert(r.real.clone()); hashes_by_name.entry(r.name.clone()).or_default().insert(r.hash.clone()); }
        rows.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.home.cmp(&b.home)));
        let skills: Vec<Value> = rows.into_iter().map(|r| json!({
            "name": r.name, "disabled": r.disabled, "home": r.home, "path": r.path, "real": r.real, "hash": r.hash, "has_manifest": r.has_manifest,
            "shadowed": reals_by_name.get(&r.name).is_some_and(|s| s.len() > 1), "diverged": hashes_by_name.get(&r.name).is_some_and(|s| s.len() > 1),
        })).collect();
        let proxy_root = fs::canonicalize(store.global_path("seats")).unwrap_or_else(|_| store.global_path("seats"));
        let proxy_prefix = format!("{}/", proxy_root.to_string_lossy().trim_end_matches('/'));
        let (mut seen_homes, mut homes_out) = (BTreeSet::<PathBuf>::new(), Vec::new());
        for pat in config_setting_words(settings.as_ref(), "door.hook_homes", CONFIG_DEFAULT_HOOK_HOMES) {
            let Some(spelled) = config_expand_pattern(&pat, fleet_home.as_deref(), user_home.as_deref()) else { continue };
            for path in config_expand_glob(&spelled, lim.max_directory_records) {
                let Ok(real) = fs::canonicalize(&path) else { continue };
                let real_str = real.to_string_lossy().into_owned();
                if !real.is_dir() || format!("{real_str}/").starts_with(&proxy_prefix) || !seen_homes.insert(real.clone()) { continue; }
                src.get_or_insert_with(|| real.clone());
                let label = config_tilde_label(&path, uh_str.as_deref());
                let files: Vec<Value> = CONFIG_HOME_FILES.iter().filter_map(|&(rel, kind)| { let fp = real.join(rel); fp.is_file().then(|| json!({"rel": rel, "kind": kind, "path": fp.display().to_string()})) }).collect();
                homes_out.push(json!({"home": label, "label": label, "path": real_str, "harness": "claude", "files": files}));
            }
        }
        match src { Some(dir) => ready_doc("configs", &dir, 0, json!({"skills": skills, "bad": bad, "files": {"homes": homes_out}})), None => unknown_doc("configs", p, &ReadError::NotFound) }
    })
}

fn find_loop_transcript(store: &BackingStore, rec: &Value, session: &str) -> Option<PathBuf> {
    if let Some(dirs) = rec.get("config_home").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(Path::new).filter(|p| p.is_absolute()).and_then(|home| fs::read_dir(home.join("projects")).ok()) {
        let mut best: Option<(u64, PathBuf)> = None;
        for d in dirs.take(store.limits().max_directory_records).flatten() {
            let Some((cand, meta)) = fleetd_infra::transcript::in_folder(&d.path(), session) else { continue };
            let mt = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            if best.as_ref().is_none_or(|(b, bp)| mt > *b || (mt == *b && cand < *bp)) { best = Some((mt, cand)); }
        }
        if let Some((_, p)) = best { return Some(p); }
    }
    let home = store.user_cache_fleet().and_then(|c| c.parent()?.parent().map(Path::to_path_buf))?;
    let agy = home.join(".gemini/antigravity-cli/brain").join(session).join(".system_generated/logs/transcript.jsonl");
    fs::symlink_metadata(&agy).is_ok_and(|m| m.file_type().is_file()).then_some(agy)
}

fn read_transcript_tail(path: &Path, cap: u64) -> Result<(u64, u64, std::sync::Arc<[u8]>), ReadError> {
    let read_unpacked = || -> Result<(u64, u64, std::sync::Arc<[u8]>), ReadError> {
        let (bytes, total) = fleetd_infra::transcript::tail_and_length(path, cap).map_err(|e| ReadError::Io(e.to_string()))?;
        Ok((total, total.saturating_sub(cap), bytes.into()))
    };
    if fleetd_infra::transcript::is_packed(path) {
        return read_unpacked();
    }
    let limit = usize::try_from(cap).unwrap_or(usize::MAX);
    let (buf, start) = read_cached_append_tail_bytes(path, limit)?;
    if fleetd_infra::transcript::tail_is_packed(path, start > 0) {
        return read_unpacked();
    }
    let total_bytes = start.saturating_add(buf.len() as u64);
    Ok((total_bytes, start, buf))
}

fn loop_window_estimate(rec: &Value) -> u64 {
    if let Some(env) = rec.get("launch_env").and_then(Value::as_object) {
        for k in ["CLAUDE_CODE_MAX_CONTEXT_TOKENS", "CLAUDE_CODE_AUTO_COMPACT_WINDOW"] {
            if let Some(n) = env.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))).filter(|&n| n > 0) { return n; }
        }
    }
    let model = sv(rec, "model");
    if model.contains("[1m]") || model.contains("[1M]") { 1_000_000 } else { 0 }
}

fn observe_loop_view(store: &BackingStore, rec: &Value) -> Value {
    let session = sv(rec, "session").trim();
    if session.is_empty() { return json!({"state": "unknown", "why": "seat has no active session id"}); }
    if !session.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) { return json!({"state": "unknown", "why": "seat session id is invalid"}); }
    let Some(tpath) = find_loop_transcript(store, rec, session) else { return json!({"state": "unknown", "session": session, "why": "no readable transcript found for seat session"}); };
    let (total_bytes, start, buf) = match read_transcript_tail(&tpath, store.limits().max_log_read_bytes.max(65_536) as u64) {
        Ok(got) => got,
        Err(e) => return json!({"state": "unknown", "session": session, "transcript": tpath.display().to_string(), "why": format!("transcript unreadable: {e}")}),
    };
    let sampled = buf.len() as u64;
    let slice = if start > 0 { buf.iter().position(|&b| b == b'\n').map_or(&[][..], |nl| &buf[nl + 1..]) } else { &buf[..] };
    let ((mut requests, mut compactions, mut ctx_now), mut floors, mut after_compact, mut last_msg_id) = ((0u64, 0u64, 0u64), Vec::new(), false, None::<String>);
    for line in slice.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
        let (rtype, sub) = (sv(&row, "type"), sv(&row, "subtype"));
        if (rtype == "system" && matches!(sub, "compact_boundary" | "microcompact_boundary")) || rtype == "compact_boundary" { compactions += 1; after_compact = true; continue; }
        let mut msg_id = None;
        let ctx = if let Some(u) = row.get("message").and_then(|m| m.get("usage")).and_then(Value::as_object) {
            msg_id = row.get("message").and_then(|m| m.get("id")).and_then(Value::as_str);
            if msg_id.is_some_and(|id| last_msg_id.as_deref() == Some(id)) { continue; }
            u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)
                .saturating_add(u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0))
                .saturating_add(u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0))
        } else if rtype == "PLANNER_RESPONSE" {
            row.get("input_tokens").and_then(Value::as_u64).unwrap_or(0).saturating_add(row.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0))
        } else { 0 };
        if ctx > 0 {
            if let Some(id) = msg_id { last_msg_id = Some(id.to_owned()); }
            requests += 1;
            ctx_now = ctx;
            if after_compact { floors.push(ctx); after_compact = false; }
        }
    }
    floors.sort_unstable();
    let floor_median = if floors.is_empty() { 0 } else { floors[floors.len() / 2] };
    let injected = if start > 0 { format!("tail sample ({sampled} of {total_bytes} bytes)") } else { format!("full transcript ({total_bytes} bytes)") };
    json!({"state": "observed", "session": session, "transcript": tpath.display().to_string(), "bytes": total_bytes, "requests": requests, "compactions": compactions, "ctx_now": ctx_now, "floor_median": floor_median, "window_estimate": loop_window_estimate(rec), "injected": injected})
}

pub(crate) fn read_loop(store: &BackingStore, primary: PathBuf, requested_seat: &str) -> PageData {
    let req = requested_seat.trim();
    match opt_doc(store, &primary) {
        Ok(Some((mut doc, bytes))) => {
            if let (false, Some(obj)) = (req.is_empty(), doc.as_object_mut()) { obj.insert("seat".into(), Value::String(req.to_owned())); }
            return ready_doc("loop state", &primary, bytes, doc);
        }
        Err(e) => return unknown_doc("loop state", &primary, &e),
        Ok(None) => {}
    }
    let sdir = store.root().join("seats");
    match read_dir_vals(store, &sdir) {
        Ok((items, bytes)) if !items.is_empty() => {
            let (mut seats, mut chosen) = (Vec::with_capacity(items.len()), None);
            for (stem, v) in items {
                let name = if sv(&v, "seat").is_empty() { stem } else { sv(&v, "seat").to_owned() };
                seats.push(json!({"seat": &name, "session": sv(&v, "session")}));
                if !req.is_empty() && name == req && chosen.is_none() { chosen = Some(v); }
            }
            let mut doc = Map::from_iter([("seat".into(), Value::String(req.to_owned())), ("seats".into(), Value::Array(seats))]);
            if !req.is_empty() { doc.insert("view".into(), chosen.map_or_else(|| json!({"state": "unknown", "why": format!("seat '{req}' not found")}), |rec| observe_loop_view(store, &rec))); }
            ready_doc("loop state", &sdir, bytes, Value::Object(doc))
        }
        Ok(_) | Err(ReadError::NotFound) => unknown_doc("loop state", &primary, &ReadError::NotFound),
        Err(e) => unknown_doc("loop state", &sdir, &e),
    }
}

fn read_trace(store: &BackingStore, primary: PathBuf) -> PageData {
    rows_or(store, "trace index", primary, |p| {
        let (mut rows, mut bytes, mut src) = (Vec::new(), 0u64, None);
        let bp = store.global_path(".state/bones-outcomes.jsonl");
        if let Ok(Some((raw, b))) = opt_jsonl(store, &bp) {
            src.get_or_insert_with(|| bp.clone()); bytes += b;
            rows.extend(raw.into_iter().map(|r| json!({"at": r["at"], "seat": "bones", "cat": "bones", "name": sv(&r, "remedy"), "detail": format!("{} {}", sv(&r, "phase"), sv(&r, "result"))})));
        }
        for ep in [store.global_path(".state/events.jsonl"), store.root().join("events/events.jsonl")] {
            if let Ok(Some((raw, b))) = opt_jsonl(store, &ep) {
                src.get_or_insert_with(|| ep.clone()); bytes += b;
                rows.extend(raw.into_iter().map(|r| json!({"at": r["ts"], "seat": sv(&r, "actor"), "cat": "event", "name": sv(&r, "verb"), "detail": format!("{} {}", sv(&r, "target"), sv(&r, "summary"))})));
            }
        }
        match src { Some(sp) => ready_rows("trace index", &sp, bytes, rows), None => unknown_doc("trace index", p, &ReadError::NotFound) }
    })
}

fn resolve_models_scores_path(store: &BackingStore, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" || trimmed.starts_with("~/") {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        let base = PathBuf::from(home);
        return Some(if trimmed == "~" { base } else { base.join(&trimmed[2..]) });
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let global = store.global_dir();
    if global.file_name().and_then(std::ffi::OsStr::to_str) == Some("_global") {
        let fleet_home = global.parent().unwrap_or(&global);
        return Some(fleet_home.join(path));
    }
    if let Some(rel) = trimmed.strip_prefix("_global/") {
        return Some(global.join(rel));
    }
    Some(global.join(path))
}

fn read_models(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "models", primary, |_| {
        let path = store.global_path("settings.json");
        match read_json_document(&path, store.limits().max_json_document_bytes) {
            Ok((doc, bytes)) => {
                let now = now_unix_f64();
                let setting = |key: &str| {
                    doc.as_object().and_then(|doc| fleetd_infra::settings_until::view_key_with_until(doc, key, now).0)
                };
                let roles = setting("models.roles").unwrap_or_else(|| json!(["serving", "trial", "comparison", "longtail", "off", "dropped"]));
                let assigns = parse_json_setting(setting("models.assign")).unwrap_or_else(|| json!({}));
                let props = parse_json_setting(setting("models.proposals")).unwrap_or_else(|| json!([]));
                let tree = parse_json_setting(setting("models.review_tree")).unwrap_or_else(|| json!(["council", "wait-for-reset"]));
                let scores_raw = setting("models.scores_file")
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "_global/model-scores.jsonl".to_owned());
                let scores_rows = resolve_models_scores_path(store, &scores_raw)
                    .and_then(|p| opt_jsonl(store, &p).ok().flatten());
                let camps: Vec<Value> = scores_rows.into_iter().flat_map(|(rows, _)| rows.into_iter().rev().take(20)).map(|r| {
                    let score = match r.get("score") { Some(Value::Number(n)) => Value::Number(n.clone()), Some(Value::String(s)) if !s.trim().is_empty() => Value::String(s.trim().to_owned()), _ => Value::Null };
                    let status = if !sv(&r, "status").is_empty() { sv(&r, "status") } else if score.is_null() { "unscored" } else { "scored" };
                    json!({"name": sv(&r, "axis"), "model": sv(&r, "subject"), "score": score, "status": status})
                }).collect();
                ready_doc("models", &path, bytes, json!({"roles": roles, "assignments": assigns, "proposals": props, "review_tree": tree, "evals": {"campaigns": camps}}))
            }
            Err(e) => unknown_doc("models", &path, &e),
        }
    })
}

fn trunk_repo_name<'a>(root: &'a str, stem: &'a str) -> &'a str {
    let p = Path::new(root);
    match p.file_name().and_then(std::ffi::OsStr::to_str) { Some(".git") => p.parent().and_then(Path::file_name).and_then(std::ffi::OsStr::to_str), other => other }.filter(|s| !s.is_empty()).unwrap_or(stem)
}

fn is_secondary_trunk_root(root: &str) -> bool {
    let p = Path::new(root);
    p.file_name().and_then(std::ffi::OsStr::to_str) == Some(".git") || p.components().any(|c| c.as_os_str().to_str().is_some_and(|s| s.ends_with("-wt")))
}

fn land_at(v: &Value) -> Option<i64> {
    let number = v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok());
    number.filter(|n| n.is_finite()).map(|n| n.floor() as i64)
        .or_else(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(v.as_str()?).map(|t| t.unix_parts().0))
}

fn landed_fab_home(store: &BackingStore) -> PathBuf {
    let global = store.global_dir();
    let fleet_home = match global.file_name().and_then(std::ffi::OsStr::to_str) {
        Some("_global") => global.parent().map(Path::to_path_buf).unwrap_or_else(|| global.clone()),
        _ => global.clone(),
    };
    let is_default_fleet = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .is_some_and(|h| fleetd_infra::fabhome::same(&fleet_home, &PathBuf::from(h).join(fleetd_infra::fabhome::FLEET_ROOT)));
    if is_default_fleet {
        return fleetd_infra::fabhome::beside(&fleet_home);
    }
    if fleet_home.file_name().and_then(std::ffi::OsStr::to_str) == Some(fleetd_infra::fabhome::FLEET_ROOT) {
        if let Some(parent) = fleet_home.parent() {
            let sibling_fab = parent.join(fleetd_infra::fabhome::FAB_ROOT);
            if fs::symlink_metadata(sibling_fab.join("_global").join("push-verdict.key")).is_ok() {
                return sibling_fab;
            }
        }
    }
    fleet_home
}

/// When the newest land receipt under any of these checkouts was written: past it, no change has one. None: no
/// receipt is there to date it by.
fn newest_receipt<'a>(roots: impl Iterator<Item = &'a str>) -> Option<i64> {
    let commons: BTreeSet<PathBuf> = roots.collect::<BTreeSet<_>>().into_iter().filter_map(resolve_landed_common_dir).collect();
    commons.iter().flat_map(|c| fs::read_dir(c.join("fleet-push-verdicts")).into_iter().flatten().flatten())
        .filter(|f| f.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|f| f.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|at| at.as_secs() as i64).max()
}

fn resolve_landed_common_dir(root: &str) -> Option<PathBuf> {
    if root.is_empty() {
        return None;
    }
    let path = Path::new(root);
    if !path.is_dir() {
        return None;
    }
    fleetd_infra::revlist_cache::gitdirs_no_spawn(path).map(|(_, common)| common)
}

fn landed_notary_labels(store: &BackingStore, roots_and_shas: &[(&str, &str)]) -> Vec<&'static str> {
    let mut labels = vec!["UNKNOWN"; roots_and_shas.len()];
    if roots_and_shas.is_empty() {
        return labels;
    }
    let fab_home = landed_fab_home(store);
    let key = fleetd_infra::notary_receipt::secret(&fab_home);
    let mut root_common: BTreeMap<&str, Option<PathBuf>> = BTreeMap::new();
    let mut by_common: BTreeMap<PathBuf, Vec<(usize, &str)>> = BTreeMap::new();
    for (idx, &(root, sha)) in roots_and_shas.iter().enumerate() {
        if !fleetd_infra::notary_receipt::is_sha(sha) {
            continue;
        }
        let common = root_common.entry(root).or_insert_with(|| resolve_landed_common_dir(root));
        if let Some(dir) = common.as_ref() {
            by_common.entry(dir.clone()).or_default().push((idx, sha));
        }
    }
    for (common, items) in by_common {
        let shas: Vec<&str> = items.iter().map(|(_, sha)| *sha).collect();
        let reads = fleetd_infra::notary_receipt::read_batch(&common, &shas, key.as_deref());
        for ((idx, _), read) in items.into_iter().zip(reads) {
            labels[idx] = match read.state {
                "unaltered" => "unaltered",
                "altered" => "ALTERED",
                "absent" => "no record",
                _ => "UNKNOWN",
            };
        }
    }
    labels
}

#[derive(Clone)]
struct LandEntry {
    at: Option<i64>,
    sha: String,
    repo: String,
    /// The project's name in the landing system, where its log holds this one: `fleet q main` speaks of it by that name.
    land_project: String,
    root: String,
    lane: String,
    author: String,
    /// The engine's log says the change was taken out again.
    undone: bool,
    legacy: Option<Value>,
}

#[derive(Default)]
struct LandLedger {
    by_sha: BTreeMap<String, LandEntry>,
    unkeyed: Vec<LandEntry>,
    sources: Vec<SourceReport>,
}

impl LandLedger {
    fn insert(&mut self, entry: LandEntry) {
        if entry.sha.is_empty() {
            self.unkeyed.push(entry);
            return;
        }
        // Prefer the latest observation, then a canonical checkout over .git or a worktree.
        let secondary = |e: &LandEntry| is_secondary_trunk_root(&e.root);
        if self.by_sha.get(&entry.sha).is_none_or(|prev| {
            (entry.at, !secondary(&entry), &prev.repo) > (prev.at, !secondary(prev), &entry.repo)
        }) {
            self.by_sha.insert(entry.sha.clone(), entry);
        }
    }
}

fn land_error(path: &Path, err: ReadError) -> SourceReport {
    SourceReport::unknown("land ledger", path, true, err.to_string())
}

/// The shipped fleet catalog (fleetd-store's shipped_fleet.json), parsed once: a key's default where the estate's
/// settings.json does not set it. As in fleetd-seats::duty::settings, read without a store dependency.
fn shipped_fleet_raw() -> &'static str {
    fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))
}

static SHIPPED_FLEET: std::sync::LazyLock<&'static Value> = std::sync::LazyLock::new(|| {
    fleetd_infra::json::compiled_in(shipped_fleet_raw())
});

/// This estate's fleet settings at one instant: the host's settings.json (an override past its `until` reads as unset,
/// fleetd_infra::settings_until, and `{add, drop}` / keyed words resolve over shipped defaults), else the shipped
/// default. Scoped to the estate, never the console process's HOME.
pub(crate) struct EstateSettings {
    doc: Option<Value>,
    now: f64,
}

impl EstateSettings {
    pub(crate) fn read(store: &BackingStore) -> Result<Self, SourceReport> {
        let path = store.global_dir().join("settings.json");
        let now = now_unix_f64();
        let doc = opt_doc(store, &path).map_err(|e| land_error(&path, e))?.map(|(mut doc, _)| {
            if let Value::Object(map) = &mut doc {
                let mut resolved = fleetd_infra::settings_until::until_view(map, now);
                fleetd_infra::settings_keyed::merge_shipped(&mut resolved, shipped_fleet_raw());
                *map = resolved;
            }
            doc
        });
        Ok(Self { doc, now })
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.doc.as_ref().and_then(Value::as_object).and_then(|doc| fleetd_infra::settings_until::over(doc, key, self.now))
            .or_else(|| SHIPPED_FLEET.get("keys")?.get(key)?.get("default"))
    }
}

/// One answer of the landing: a change that came to main, or one that was sent back.
pub(crate) struct LandRun {
    pub(crate) landed: bool,
    /// In seconds.
    pub(crate) at: i64,
    pub(crate) lane: String,
    pub(crate) seat: String,
    /// What was handed in.
    pub(crate) tip: String,
}

/// What the landing answered, a project's oldest landing first, then what it sent back.
pub(crate) fn read_land_runs(store: &BackingStore) -> Result<Vec<LandRun>, SourceReport> {
    let mut rows = Vec::new();
    for project in engine_lands(store)? {
        rows.extend(project.said.landed.iter().map(|l| LandRun { landed: true, at: ms_to_s(l.at_ms), lane: l.branch.clone(), seat: l.author.clone(),
            tip: l.asked.as_ref().map(|(tip, _)| tip.to_string()).unwrap_or_default() }));
        rows.extend(project.said.back.iter().map(|b| LandRun { landed: false, at: ms_to_s(b.at_ms), lane: b.branch.clone(), seat: b.author.clone(),
            tip: b.tip.as_ref().map(ToString::to_string).unwrap_or_default() }));
    }
    Ok(rows)
}

fn ms_to_s(ms: u64) -> i64 { i64::try_from(ms / 1000).unwrap_or(i64::MAX) }

fn engine_lands(store: &BackingStore) -> Result<Vec<crate::engine_lands::Project>, SourceReport> {
    crate::engine_lands::read(&store.global_dir()).map_err(|(path, why)| SourceReport::unknown("landing log", &path, true, why))
}

/// What a land-ledger read answers: the heads and the source reports.
struct LandRead {
    entries: Vec<LandEntry>,
    sources: Vec<SourceReport>,
    /// The engine readings these entries hold, so a kept summary knows when they moved.
    engine_turn: u64,
    /// Said when a repo's main moved on long after its newest row here.
    stopped: Option<String>,
}

/// How far a repo's main may be ahead of the newest landing on record before the record is said to have stopped.
const RECORD_STOPPED_AFTER_S: i64 = 3600;

/// Adds what the landing's logs hold: one row a commit, so a landing that a trunk snapshot saw too is counted once, and the
/// landing dates and names it. Answers the number of the readings used.
fn read_engine_lands(store: &BackingStore, ledger: &mut LandLedger) -> Result<u64, SourceReport> {
    let projects = engine_lands(store)?;
    if projects.is_empty() {
        return Ok(0);
    }
    let settings = EstateSettings::read(store)?;
    // The rows of land.next.projects, the estate's own first: one says which repository a project is.
    let shipped = SHIPPED_FLEET.get("keys").and_then(|k| k.get("land.next.projects")?.get("default"));
    let rows: Vec<String> = [settings.get("land.next.projects"), shipped].into_iter().flatten().filter_map(Value::as_array).flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let mut roots: Vec<String> = ledger.by_sha.values().map(|e| e.root.clone()).filter(|r| !r.is_empty()).collect();
    roots.sort_by_key(|r| (is_secondary_trunk_root(r), r.len(), r.clone()));
    roots.dedup();
    let mut turn = 0;
    let mut root_ids: BTreeMap<&str, String> = BTreeMap::new();
    for project in projects {
        turn += project.turn;
        let url = fleetd_land::project::named(&project.name, &rows).ok().map(|p| fleetd_infra::routeread::normalize_remote(&p.url));
        let root = url
            .and_then(|url| {
                roots.iter().find(|r| {
                    let key = r.as_str();
                    if let Some(id) = root_ids.get(key) {
                        return id == &url;
                    }
                    if !Path::new(key).is_dir() {
                        return false;
                    }
                    let id = fleetd_infra::routeread::project_identity(Path::new(key));
                    let matched = id == url;
                    root_ids.insert(key, id);
                    matched
                })
            })
            .cloned()
            .unwrap_or_default();
        let repo = trunk_repo_name(&root, &project.name).to_owned();
        for land in &project.said.landed {
            let sha = land.commit.to_string();
            let known = ledger.by_sha.entry(sha.clone()).or_insert_with(|| LandEntry { at: None, sha, repo: repo.clone(), land_project: String::new(), root: root.clone(),
                lane: String::new(), author: String::new(), undone: false, legacy: None });
            (known.at, known.undone) = (Some(ms_to_s(land.at_ms)), land.out.is_some());
            (known.lane, known.author, known.land_project) = (land.change.0.clone(), land.author.clone(), project.name.clone());
        }
        ledger.sources.push(SourceReport::ready("landing log", &store.global_path("land"), true, 0));
    }
    Ok(turn)
}

/// "this record stopped at TIME": a repo whose main was written here over an hour after the newest landing on record.
/// The ref file's own time is read, so no git runs.
fn record_stopped(store: &BackingStore, ledger: &LandLedger) -> Option<String> {
    let now = now_unix_f64() as i64;
    let mut repos: BTreeMap<&str, (i64, BTreeSet<&str>)> = BTreeMap::new();
    for e in ledger.by_sha.values().filter(|e| !e.repo.is_empty()) {
        let Some(at) = e.at.filter(|at| (0..=now).contains(at)) else { continue };
        let slot = repos.entry(&e.repo).or_default();
        slot.0 = slot.0.max(at);
        slot.1.insert(&e.root);
    }
    let moved = |root: &str| ["refs/remotes/origin/main", "refs/heads/main"].iter()
        .filter(|_| !root.is_empty())
        .filter_map(|r| fs::metadata(Path::new(root).join(".git").join(r)).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .max();
    let (repo, at) = repos.iter()
        .filter(|(_, (at, roots))| roots.iter().filter_map(|r| moved(r)).max().is_some_and(|m| m - at > RECORD_STOPPED_AFTER_S))
        .map(|(repo, (at, _))| (*repo, *at))
        .max_by_key(|(_, at)| *at)?;
    let zone = EstateSettings::read(store).ok().and_then(|s| s.get("away.ending_tz").and_then(Value::as_str).map(str::to_owned));
    let zone = fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), zone.as_deref().unwrap_or("America/Los_Angeles")).unwrap_or_else(|_| fleetd_infra::time::Zone::utc());
    let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(at, 0)?.format_utc_seconds();
    Some(format!("this record stopped at {} ({repo})", crate::decisions::owner_when(&stamp, &zone, now)))
}

const TRUNK_LANDS_CACHE_MAX: usize = 16;

#[derive(Clone, PartialEq, Eq)]
struct TrunkLandsCacheKey {
    stamp: TrunkLandsStamp,
    max_json_document_bytes: usize,
    max_directory_records: usize,
}

struct TrunkLandsCacheEntry {
    key: TrunkLandsCacheKey,
    entries: Arc<Vec<LandEntry>>,
    bytes: u64,
    approx_bytes: usize,
}

#[derive(Default)]
struct TrunkLandsCache {
    /// Most-recently-used at the back; bounded by `TRUNK_LANDS_CACHE_MAX`.
    dirs: Vec<(PathBuf, TrunkLandsCacheEntry)>,
    bytes: usize,
}

impl TrunkLandsCache {
    fn remove(&mut self, dir: &Path) {
        if let Some(idx) = self.dirs.iter().position(|(p, _)| p == dir) {
            let (_, old) = self.dirs.remove(idx);
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn get(&mut self, dir: &Path, key: &TrunkLandsCacheKey) -> Option<(Arc<Vec<LandEntry>>, u64)> {
        let idx = self.dirs.iter().position(|(p, e)| p == dir && e.key == *key)?;
        let item = self.dirs.remove(idx);
        let out = (Arc::clone(&item.1.entries), item.1.bytes);
        self.dirs.push(item);
        Some(out)
    }

    fn put(&mut self, dir: PathBuf, key: TrunkLandsCacheKey, entries: Arc<Vec<LandEntry>>, bytes: u64) {
        self.remove(&dir);
        while self.dirs.len() >= TRUNK_LANDS_CACHE_MAX {
            let (_, old) = self.dirs.remove(0);
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
        let approx_bytes = dir
            .as_os_str()
            .len()
            .saturating_add(entries.len().saturating_mul(std::mem::size_of::<LandEntry>()))
            .saturating_add(
                entries
                    .iter()
                    .map(|e| e.sha.capacity() + e.repo.capacity() + e.root.capacity() + e.lane.capacity())
                    .sum::<usize>(),
            )
            .saturating_add(256);
        self.bytes = self.bytes.saturating_add(approx_bytes);
        self.dirs.push((dir, TrunkLandsCacheEntry { key, entries, bytes, approx_bytes }));
    }
}

static TRUNK_LANDS_CACHE: OnceLock<Mutex<TrunkLandsCache>> = OnceLock::new();

fn trunk_lands_cache() -> &'static Mutex<TrunkLandsCache> {
    TRUNK_LANDS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![trunk_lands_cache_census()]));
        Mutex::new(TrunkLandsCache::default())
    })
}

fn trunk_lands_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "console.estate.trunk_lands",
        "estate_readers.rs:TRUNK_LANDS_CACHE",
        "TRUNK_LANDS_CACHE_MAX",
    )
    .bound(TRUNK_LANDS_CACHE_MAX);
    let Some(cache) = TRUNK_LANDS_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.entries(st.dirs.len()).bytes(st.bytes as u64))
}

type TrunkLandsLoaded = (Arc<Vec<LandEntry>>, u64);

fn read_trunk_lands_cached(store: &BackingStore, dir: &Path) -> Result<Option<TrunkLandsLoaded>, SourceReport> {
    let lim = store.limits();
    let stamp_of = || {
        settled_trunk_lands_stamp(dir, lim.max_directory_records).map(|stamp| TrunkLandsCacheKey {
            stamp,
            max_json_document_bytes: lim.max_json_document_bytes,
            max_directory_records: lim.max_directory_records,
        })
    };
    let before = stamp_of();
    if let (Some(key), Ok(mut c)) = (&before, trunk_lands_cache().lock()) {
        if let Some((entries, bytes)) = c.get(dir, key) {
            return Ok((!entries.is_empty()).then_some((entries, bytes)));
        }
    }
    let parsed = match read_dir_vals(store, dir) {
        Ok((files, bytes)) if !files.is_empty() => {
            let mut out = Vec::new();
            for (stem, doc) in files {
                let root = sv(&doc, "root");
                let repo = trunk_repo_name(root, &stem);
                let rows = doc["lands"]
                    .as_array()
                    .ok_or_else(|| land_error(dir, ReadError::Shape(format!("{stem}: expected lands array"))))?;
                for row in rows {
                    out.push(LandEntry {
                        at: land_at(&row["at"]),
                        sha: sv(row, "sha").to_owned(),
                        repo: repo.to_owned(),
                        land_project: String::new(),
                        root: root.to_owned(),
                        lane: sv(row, "subject").to_owned(),
                        author: String::new(),
                        undone: false,
                        legacy: None,
                    });
                }
            }
            Some((Arc::new(out), bytes))
        }
        Ok(_) | Err(ReadError::NotFound) => None,
        Err(e) => {
            if let Ok(mut c) = trunk_lands_cache().lock() {
                c.remove(dir);
            }
            return Err(land_error(dir, e));
        }
    };
    if let Some(key) = before.filter(|b| stamp_of().as_ref() == Some(b)) {
        let (entries, bytes) = parsed
            .as_ref()
            .map_or_else(|| (Arc::new(Vec::new()), 0), |(e, b)| (Arc::clone(e), *b));
        if let Ok(mut c) = trunk_lands_cache().lock() {
            c.put(dir.to_path_buf(), key, entries, bytes);
        }
    }
    Ok(parsed)
}

fn land_entries(store: &BackingStore, legacy: Option<&Path>) -> Result<LandRead, SourceReport> {
    let mut ledger = LandLedger::default();
    let dir = store.global_path(".state/trunk-lands");
    if let Some((entries, bytes)) = read_trunk_lands_cached(store, &dir)? {
        ledger.sources.push(SourceReport::ready("land ledger", &dir, true, bytes));
        for entry in entries.iter() {
            ledger.insert(entry.clone());
        }
    }
    let engine_turn = read_engine_lands(store, &mut ledger)?;
    // Even an empty current ledger is an answer. Never resurrect a stale export over it.
    if let Some(legacy) = legacy.filter(|_| ledger.sources.is_empty()) {
        let (rows, bytes) = read_jsonl_tail::<Value>(legacy, store.limits().max_log_read_bytes, usize::MAX)
            .map_err(|e| land_error(legacy, e))?;
        ledger.sources.push(SourceReport::ready("land ledger", legacy, true, bytes));
        for row in rows {
            ledger.insert(LandEntry { at: row.get("ts").or_else(|| row.get("at")).and_then(land_at), sha: sv(&row, "sha").to_owned(),
                repo: sv2(&row, "repo", "project").to_owned(), land_project: String::new(), root: String::new(), lane: String::new(), author: String::new(), undone: false, legacy: Some(row) });
        }
    }
    let stopped = record_stopped(store, &ledger);
    Ok(LandRead {
        engine_turn,
        stopped,
        entries: ledger.by_sha.into_values().chain(ledger.unkeyed).collect(),
        sources: ledger.sources,
    })
}

/// Whether a notary label tells the reader anything about its change.
pub(crate) fn says_something(label: &str) -> bool { !matches!(label, "" | "UNKNOWN" | "no record") }

fn read_landed(store: &BackingStore, primary: PathBuf) -> PageData {
    use fleetd_infra::time::UtcTimestamp;
    let LandRead { mut entries, sources, stopped, .. } = match land_entries(store, Some(&primary)) {
        Ok(read) => read,
        Err(report) => return PageData::unknown(report),
    };
    entries.sort_by(|a, b| (a.at, &a.sha, &a.repo).cmp(&(b.at, &b.sha, &b.repo)));
    let cap = store.limits().lands_shown.min(store.limits().max_log_rows);
    let roots: BTreeSet<String> = entries.iter().map(|e| e.root.clone()).collect();
    entries.drain(..entries.len().saturating_sub(cap));
    // Only the displayed heads need receipts. Legacy-only homes already carry their labels.
    let refs: Vec<_> = entries.iter().filter(|e| e.legacy.is_none()).map(|e| (e.root.as_str(), e.sha.as_str())).collect();
    let mut verdicts = landed_notary_labels(store, &refs).into_iter();
    // Each land's own words, one git read per checkout.
    let mut by_common: BTreeMap<PathBuf, Vec<&str>> = BTreeMap::new();
    for (root, sha) in &refs {
        if let Some(common) = resolve_landed_common_dir(root) { by_common.entry(common).or_default().push(sha); }
    }
    let subjects: BTreeMap<String, String> = by_common.iter().flat_map(|(common, shas)| commit_subjects(common, shas)).collect();
    drop(refs);
    let rows: Vec<Value> = entries.into_iter().map(|e| {
        if let Some(row) = e.legacy { return row; }
        let ts = e.at.and_then(|at| UtcTimestamp::from_unix_parts(at, 0)).map(UtcTimestamp::format_utc_seconds);
        let lane = if e.undone { format!("{} (undone)", e.lane) } else { e.lane };
        json!({"ts": ts, "subject": subjects.get(&e.sha), "sha": e.sha, "project": e.repo, "repo": e.repo, "land_project": e.land_project, "lane": lane, "author": e.author, "undone": e.undone, "notary": verdicts.next()})
    }).collect();
    let silent = !rows.iter().any(|r| says_something(sv(r, "notary")));
    let mut facts = Map::from_iter([("rows".into(), Value::Array(rows))]);
    if silent {
        facts.insert("receipts_until".into(), json!(newest_receipt(roots.iter().map(String::as_str))));
    }
    if let Some(stopped) = stopped {
        facts.insert("stopped".into(), Value::from(stopped));
    }
    PageData::ready(sources, facts)
}

pub(crate) struct LandSummary {
    pub day: usize,
    /// Those of the last hour.
    pub hour: usize,
    pub repos: usize,
    pub newest: Option<(i64, String)>,
    pub stopped: Option<String>,
}

fn land_failure(report: SourceReport) -> String {
    report.why.unwrap_or_else(|| "land ledger unread".into())
}

const LAND_SUMMARY_CACHE_MAX: usize = 32;
/// The oldest held summary a waiting draw is given while it is folded anew behind.
const LAND_SUMMARY_HELD: Duration = Duration::from_secs(600);
/// One fold behind the page at a time.
static LAND_SUMMARY_FOLDING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, PartialEq, Eq)]
struct LandSummaryStamps {
    settings: Option<FileStamp>,
    trunk_dir: Option<FileStamp>,
    trunk_files: Vec<(String, FileStamp)>,
    legacy_file: Option<FileStamp>,
    max_log_read_bytes: usize,
    max_json_document_bytes: usize,
    max_directory_records: usize,
    engine_turn: u64,
}

struct LandSummaryCacheEntry {
    tick: u64,
    stamps: LandSummaryStamps,
    /// When the ledgers last stood as this entry was folded from.
    current: std::time::Instant,
    repos: usize,
    dated: Vec<(i64, String)>,
    stopped: Option<String>,
    approx_bytes: usize,
}

#[derive(Default)]
struct LandSummaryCache {
    tick: u64,
    bytes: usize,
    entries: BTreeMap<PathBuf, LandSummaryCacheEntry>,
}

impl LandSummaryCache {
    fn remove(&mut self, key: &Path) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn insert(&mut self, key: PathBuf, stamps: LandSummaryStamps, repos: usize, dated: Vec<(i64, String)>, stopped: Option<String>) {
        self.remove(&key);
        while self.entries.len() >= LAND_SUMMARY_CACHE_MAX {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        let approx_bytes = key
            .as_os_str()
            .len()
            .saturating_add(dated.capacity().saturating_mul(std::mem::size_of::<(i64, String)>()))
            .saturating_add(dated.iter().map(|(_, r)| r.capacity()).sum::<usize>())
            .saturating_add(256);
        self.bytes = self.bytes.saturating_add(approx_bytes);
        self.entries.insert(
            key,
            LandSummaryCacheEntry { tick: self.tick, stamps, current: std::time::Instant::now(), repos, dated, stopped, approx_bytes },
        );
    }
}

static LAND_SUMMARY_CACHE: OnceLock<Mutex<LandSummaryCache>> = OnceLock::new();

fn land_summary_cache() -> &'static Mutex<LandSummaryCache> {
    LAND_SUMMARY_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![land_summary_cache_census()]));
        Mutex::new(LandSummaryCache::default())
    })
}

fn land_summary_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "console.estate.land_summary",
        "estate_readers.rs:LAND_SUMMARY_CACHE",
        "LAND_SUMMARY_CACHE_MAX",
    )
    .bound(LAND_SUMMARY_CACHE_MAX);
    let Some(cache) = LAND_SUMMARY_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.entries(st.entries.len()).bytes(st.bytes as u64))
}

/// Settled stamp of an optional regular file: `Some(None)` if NotFound, `Some(Some(stamp))` if
/// settled non-symlink regular file, `None` if symlink, non-regular, unreadable, or unsettled.
fn settled_opt_file_stamp(path: &Path) -> Option<Option<FileStamp>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
        Ok(meta) if !meta.file_type().is_file() => None,
        Ok(_) => settled_file_stamp(path).map(Some),
    }
}

type TrunkLandsStamp = (Option<FileStamp>, Vec<(String, FileStamp)>);

/// Settled stamp of `.state/trunk-lands` and every `.json` file inside it.
fn settled_trunk_lands_stamp(dir: &Path, max_records: usize) -> Option<TrunkLandsStamp> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some((None, Vec::new())),
        Err(_) => return None,
        Ok(meta) if !meta.file_type().is_dir() => return None,
        Ok(_) => {}
    }
    let dir_stamp = settled_dir_stamp(dir)?;
    let rd = fs::read_dir(dir).ok()?;
    let mut files = Vec::new();
    for entry in rd.take(max_records + 1) {
        let entry = entry.ok()?;
        let path = entry.path();
        if path.extension().and_then(|x| x.to_str()) == Some("json") {
            let name = path.file_name()?.to_str()?.to_owned();
            let st = settled_file_stamp(&path)?;
            files.push((name, st));
        }
    }
    if files.len() > max_records {
        return None;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Some((Some(dir_stamp), files))
}

fn summarize_cached_lands(repos: usize, dated: &[(i64, String)]) -> LandSummary {
    let now = now_unix_f64() as i64;
    let (mut day, mut hour, mut newest) = (0, 0, None);
    for (at, repo) in dated {
        if !(0..=now).contains(at) {
            continue;
        }
        let age = now - *at;
        if age <= 86_400 {
            day += 1;
        }
        hour += usize::from(age <= 3_600);
        if newest.as_ref().is_none_or(|(best, _)| age < *best) {
            newest = Some((age, repo.clone()));
        }
    }
    LandSummary { day, hour, repos, newest, stopped: None }
}

fn with_land_summary_cache<R>(
    store: &BackingStore,
    fold: impl FnOnce(usize, &[(i64, String)], &Option<String>) -> R,
) -> Result<R, String> {
    let global = store.global_dir();
    let lim = store.limits();
    let legacy_path = store.global_path("lands.jsonl");
    let stamps = |engine_turn: u64| -> Option<LandSummaryStamps> {
        let settings = settled_opt_file_stamp(&store.global_path("settings.json"))?;
        let (trunk_dir, trunk_files) = settled_trunk_lands_stamp(&store.global_path(".state/trunk-lands"), lim.max_directory_records)?;
        Some(LandSummaryStamps {
            settings, trunk_dir, trunk_files, engine_turn,
            legacy_file: settled_opt_file_stamp(&legacy_path)?,
            max_log_read_bytes: lim.max_log_read_bytes,
            max_json_document_bytes: lim.max_json_document_bytes,
            max_directory_records: lim.max_directory_records,
        })
    };
    let before = stamps(engine_lands(store).map_err(land_failure)?.iter().map(|p| p.turn).sum());
    if let Ok(mut c) = land_summary_cache().lock() {
        c.tick = c.tick.wrapping_add(1);
        let tick = c.tick;
        if let Some(e) = c.entries.get_mut(&global) {
            let same = before.as_ref() == Some(&e.stamps);
            if same {
                e.current = std::time::Instant::now();
            }
            let age = e.current.elapsed();
            if same || (crate::engine_lands::waited() && age <= LAND_SUMMARY_HELD) {
                if !same {
                    fold_land_summary_behind(store);
                    crate::engine_lands::given_from(age);
                }
                e.tick = tick;
                return Ok(fold(e.repos, &e.dated, &e.stopped));
            }
        }
    }
    let LandRead { entries, engine_turn, stopped, .. } = match land_entries(store, Some(&legacy_path)) {
        Ok(read) => read,
        Err(report) => {
            if let Ok(mut c) = land_summary_cache().lock() {
                c.remove(&global);
            }
            return Err(land_failure(report));
        }
    };
    let repos = entries.iter().map(|e| &e.repo).filter(|r| !r.is_empty()).collect::<BTreeSet<_>>().len();
    let dated: Vec<(i64, String)> = entries.iter().filter_map(|e| Some((e.at?, e.repo.clone()))).collect();
    let out = fold(repos, &dated, &stopped);
    if let Some(stamps) = before.filter(|b| stamps(engine_turn).as_ref() == Some(b)) {
        if let Ok(mut c) = land_summary_cache().lock() {
            c.insert(global, stamps, repos, dated, stopped);
        }
    }
    Ok(out)
}

fn fold_land_summary_behind(store: &BackingStore) {
    struct Over;
    impl Drop for Over { fn drop(&mut self) { LAND_SUMMARY_FOLDING.store(false, Ordering::Release); } }
    if LAND_SUMMARY_FOLDING.swap(true, Ordering::Acquire) {
        return;
    }
    let (over, store) = (Over, store.clone());
    // A thread that does not start drops `over`, and the next draw tries again.
    let _ = std::thread::Builder::new().name("land-summary".into()).spawn(move || {
        let _over = over;
        // A ledger that does not read empties the entry, so the next draw reads it and says why.
        let _ = fleetd_infra::dutyio::fold("land-summary", || with_land_summary_cache(&store, |_, _, _| ()));
    });
}

/// The landings of the last day, of the same ledgers Landed reads.
/// Uses a bounded, heap-registered, racy-clean stat-keyed cache (`LAND_SUMMARY_CACHE`) over the settled stamps of the small
/// ledgers and the number of the landing logs' last reading, so repeated Home refreshes avoid re-parsing them while `day`
/// and `newest_age_s` stay exact against live `now`.
pub(crate) fn land_summary(store: &BackingStore) -> Result<LandSummary, String> {
    with_land_summary_cache(store, |repos, dated, stopped| {
        let mut summary = summarize_cached_lands(repos, dated);
        summary.stopped.clone_from(stopped);
        summary
    })
}

pub(crate) fn newest_land_by_repo(store: &BackingStore) -> Result<BTreeMap<String, i64>, String> {
    with_land_summary_cache(store, |_repos, dated, _stopped| {
        let now = now_unix_f64() as i64;
        let mut newest: BTreeMap<String, i64> = BTreeMap::new();
        for (at, repo) in dated {
            if repo.is_empty() || !(0..=now).contains(at) {
                continue;
            }
            let slot = newest.entry(repo.clone()).or_insert(*at);
            if *at > *slot {
                *slot = *at;
            }
        }
        newest
    })
}

/// Each commit's own subject line, in one git read; a land or a bare merge ("land lane/x", "Merge remote-tracking branch
/// ..."), which names no change, is said by the newest change of the side it brought in. A commit this checkout does not
/// hold is left out, and so is every one when git does not answer: the caller then names the land by its lane.
fn commit_subjects(common: &Path, shas: &[&str]) -> Vec<(String, String)> {
    let shas: Vec<&str> = shas.iter().copied().filter(|sha| fleetd_infra::notary_receipt::is_sha(sha)).collect();
    // With no commit named, git would answer for HEAD.
    if shas.is_empty() { return Vec::new(); }
    let mut git = std::process::Command::new("git");
    git.args(fleetd_infra::child::QUIET_GIT).arg("--git-dir").arg(common)
        .args(["log", "--no-show-signature", "--format=%H%x09%P%x09%s", "--date-order", "--ignore-missing", "-n", "3000"]).args(&shas)
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = match fleetd_infra::child::capped(&mut git, None, std::time::Duration::from_secs(5), 1 << 20) {
        Ok(done) if done.ok() => done.out_text(),
        _ => return Vec::new(),
    };
    let read: std::collections::HashMap<&str, (Vec<&str>, &str)> = out.lines().filter_map(|l| {
        let mut parts = l.splitn(3, '\t');
        Some((parts.next()?, (parts.next()?.split(' ').collect(), parts.next()?)))
    }).collect();
    let names_none = |said: &str| { let own = said.strip_prefix("land ").unwrap_or(said); own.starts_with("Merge ") || said.starts_with("land lane/") };
    shas.iter().filter_map(|&sha| {
        let (parents, said) = read.get(sha)?;
        let mut said = *said;
        if names_none(said) {
            // Down the brought side's own line, past its merges of main, to its newest change.
            let mut at = parents.get(1);
            while let Some((up, its)) = at.and_then(|c| read.get(c)) {
                if up.len() < 2 { said = its; break; }
                at = up.first();
            }
        }
        Some((sha.to_owned(), said.to_owned()))
    }).collect()
}

/// Whether the listed lands show that receipts have stopped: at least one has none, and no other could be read.
fn rows_hold_no_receipt(doc: &Value) -> bool {
    let states = || doc["rows"].as_array().into_iter().flatten().filter_map(|r| r["state"].as_str());
    states().any(|s| s == "absent") && states().all(|s| matches!(s, "absent" | "unreadable"))
}

pub(crate) fn signing_lands(store: &BackingStore) -> Value {
    use fleetd_infra::time::UtcTimestamp;
    let dir = store.global_path(".state/trunk-lands");
    // The SAME land ledger `/landed` reads (two surfaces of one fact): trunk-lands files, the pushed-head runs and the
    // legacy export, deduped by SHA. No `legacy` path here — the signing page reads the live ledger, not a fallback export.
    let LandRead { mut entries, sources, .. } = match land_entries(store, None) {
        Ok(read) => read,
        Err(report) => {
            // A read error names it; the ledger could not be read, so there is nothing to answer from.
            return json!({"state": "unreadable", "why": report.why.unwrap_or_else(|| "the land ledger could not be read".into())});
        }
    };
    if entries.is_empty() {
        return json!({"state": "no record", "why": "the push hook keeps no land folder here yet"});
    }
    // Oldest-first, then cap to the newest `lands_shown` (the draw shows the newest; `recent` says which keep a receipt).
    entries.sort_by(|a, b| (a.at, &a.sha, &a.repo).cmp(&(b.at, &b.sha, &b.repo)));
    let cap = store.limits().lands_shown.min(store.limits().max_log_rows);
    let capped = entries.len() > cap;
    // The roots of the whole ledger: the newest lands may name no checkout at all.
    let roots: BTreeSet<String> = entries.iter().map(|e| e.root.clone()).collect();
    entries.drain(..entries.len().saturating_sub(cap));
    let bytes: u64 = sources.iter().map(|s| s.bytes_read).sum();
    let mut rows: Vec<Value> = Vec::with_capacity(entries.len());
    let fab_home = landed_fab_home(store);
    let key = fleetd_infra::notary_receipt::secret(&fab_home);
    let mut root_common: BTreeMap<&str, Option<PathBuf>> = BTreeMap::new();
    let mut entry_has_common: Vec<bool> = vec![false; entries.len()];
    let mut by_common: BTreeMap<PathBuf, Vec<(usize, &str)>> = BTreeMap::new();
    for (idx, e) in entries.iter().enumerate() {
        if e.sha.is_empty() {
            continue;
        }
        let common = root_common
            .entry(e.root.as_str())
            .or_insert_with(|| resolve_landed_common_dir(&e.root));
        if let Some(dir) = common.as_ref() {
            entry_has_common[idx] = true;
            by_common.entry(dir.clone()).or_default().push((idx, e.sha.as_str()));
        }
    }
    let mut batch_reads: Vec<Option<fleetd_infra::notary_receipt::Read>> = (0..entries.len()).map(|_| None).collect();
    let mut subjects: BTreeMap<String, String> = BTreeMap::new();
    for (common, items) in by_common {
        let shas: Vec<&str> = items.iter().map(|(_, sha)| *sha).collect();
        subjects.extend(commit_subjects(&common, &shas));
        #[cfg(test)]
        SIGNING_LANDS_BATCH_CALLS.with(|c| c.set(c.get() + 1));
        let reads = fleetd_infra::notary_receipt::read_batch(&common, &shas, key.as_deref());
        for ((idx, _), read) in items.into_iter().zip(reads) {
            batch_reads[idx] = Some(read);
        }
    }
    for (idx, e) in entries.iter().enumerate() {
        let subject = subjects.get(e.sha.as_str()).map_or(e.lane.as_str(), String::as_str);
        let ts = e.at.and_then(|at| UtcTimestamp::from_unix_parts(at, 0)).map(UtcTimestamp::format_utc_seconds);
        let mut row = json!({"sha": e.sha, "at": e.at.map(|at| at as f64), "ts": ts, "subject": subject, "state": "unchecked", "why": ""});
        if !e.sha.is_empty() {
            if !entry_has_common[idx] {
                // The land names a checkout that is not here (a root from another host, or a removed repo):
                // the receipt folder lives beside it, so nothing can be read.
                row["state"] = json!("unreadable");
                row["why"] = json!("the land names a checkout that is not on this host");
                rows.push(row);
                continue;
            }
            match batch_reads[idx].take() {
                Some(read) => {
                    row["state"] = json!(read.state);
                    row["why"] = json!(read.reason);
                    if read.state == "unaltered" {
                        let counts = |field: &str| read.record.as_ref().and_then(|rec| rec.get(field)).and_then(|v| match v {
                            fleetd_infra::pyjson::PyJson::Array(items) => Some(items.len()),
                            _ => None,
                        });
                        let verdict = read.record.as_ref().and_then(|rec| rec.get("verdict")).and_then(|v| match v {
                            fleetd_infra::pyjson::PyJson::Str(s) => Some(s.clone()),
                            _ => None,
                        });
                        row["verdict"] = json!(verdict.unwrap_or_default());
                        row["ran"] = json!(counts("ran"));
                        row["selected"] = json!(counts("modules"));
                        row["reds"] = json!(counts("reds"));
                        if let Some(at) = read.record.as_ref().and_then(|rec| rec.get("at")) {
                            let at = match at {
                                fleetd_infra::pyjson::PyJson::Int(s) => s.parse::<f64>().ok(),
                                fleetd_infra::pyjson::PyJson::Float(f) => Some(*f),
                                _ => None,
                            };
                            if let Some(at) = at {
                                row["at"] = json!(at);
                            }
                        }
                    }
                }
                // A non-SHA land has no receipt to read; the notary reader's own state names that.
                None => {
                    row["state"] = json!("unchecked");
                    row["why"] = json!("the land is not named by a receipt SHA");
                }
            }
        } else {
            row["why"] = json!("the land names no SHA");
        }
        rows.push(row);
    }
    rows.reverse();
    let oldest = rows.iter().filter_map(|r| r["at"].as_f64()).fold(None::<f64>, |best: Option<f64>, at| Some(at.min(best.unwrap_or(at))));
    let recent: Vec<Value> = rows.iter().take(10).map(|r| json!({
        "sha": r["sha"], "ts": r["ts"],
        "receipt": match r["state"].as_str().unwrap_or("") {
            "unaltered" => "unaltered", "altered" => "altered", "absent" => "no record",
            "unreadable" => "unreadable", _ => "not recorded yet",
        },
    })).collect();
    let mut doc = json!({"state": "ok", "repo": "", "folder": dir.display().to_string(), "capped": capped, "rows": rows, "recent": recent});
    // The day's count is Home's own, never the length of the list cut above.
    if let Ok(summary) = land_summary(store) {
        doc["day"] = json!(summary.day);
        doc["partial"] = json!(summary.stopped.is_some());
    }
    if rows_hold_no_receipt(&doc) {
        doc["receipts_until"] = json!(newest_receipt(roots.iter().map(String::as_str)));
    }
    if let Some(oldest) = oldest {
        doc["oldest"] = json!(oldest);
    } else {
        doc["oldest"] = Value::Null;
    }
    if bytes > 0 {
        doc["bytes_read"] = json!(bytes);
    }
    doc
}

fn parse_json_setting(val: Option<Value>) -> Option<Value> { match val { Some(Value::String(s)) => serde_json::from_str(&s).ok(), other => other } }

fn latest_node_summary(store: &BackingStore) -> (usize, usize, f64) {
    let Ok(Some((rows, _))) = opt_jsonl(store, &store.global_path(".state/utilization.jsonl")) else { return (0, 0, 0.0) };
    let Some(snap) = rows.into_iter().last() else { return (0, 0, 0.0) };
    let nodes = snap["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    (nodes.len(), nodes.iter().filter(|n| sv(n, "state") == "UP").count(), nodes.iter().filter_map(|n| n["free_cores"].as_f64()).sum())
}

fn mtime_s(path: &Path) -> u64 { fs::metadata(path).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()) }

fn newest_release_file(releases_dir: &Path, filename: &str) -> Option<PathBuf> {
    let mut cands: Vec<(u64, PathBuf)> = fs::read_dir(releases_dir).ok()?.flatten().map(|e| e.path().join(filename)).filter(|p| p.is_file()).map(|p| (mtime_s(&p), p)).collect();
    cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    cands.into_iter().next().map(|(_, p)| p)
}

#[cfg(test)]
thread_local! {
    static SIGNING_LANDS_BATCH_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod part13q_signing_lands_tests {
    use super::*;
    use crate::backing::ReadLimits;
    use fleetd_infra::crypto::{hmac_sha256_hex, sha256_hex};
    use fleetd_infra::pyjson::{self, PyJson};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    #[test]
    fn signing_lands_groups_by_common_dir_into_one_read_batch_call() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-signing-batch-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"])
                .arg(&repo)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {:?} failed", args);
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&["add", "base.txt"]);
        git(&["commit", "-q", "-m", "base"]);
        let mut prev_sha = git(&["rev-parse", "HEAD"]);
        let mut prev_tree = git(&["rev-parse", "HEAD^{tree}"]);

        let key = b"0123456789abcdef0123456789abcdef";
        let estate = root.join("estate");
        let global = estate.join("_global");
        fs::create_dir_all(global.join(".state/trunk-lands")).unwrap();
        let key_path = global.join("push-verdict.key");
        fs::write(&key_path, key).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();

        let verdicts = repo.join(".git/fleet-push-verdicts");
        fs::create_dir_all(&verdicts).unwrap();
        let mut lands = Vec::new();
        for i in 0..8 {
            let fname = format!("f{i}.txt");
            fs::write(repo.join(&fname), format!("v{i}\n")).unwrap();
            git(&["add", &fname]);
            git(&["commit", "-q", "-m", &format!("c{i}")]);
            let sha = git(&["rev-parse", "HEAD"]);
            let tree = git(&["rev-parse", "HEAD^{tree}"]);
            let at = 1_794_306_000 + i * 10;
            let mut pairs = vec![
                ("v".to_owned(), PyJson::int(1)),
                ("remote".into(), PyJson::str("origin")),
                ("ref".into(), PyJson::str("refs/heads/main")),
                ("base".into(), PyJson::str(&prev_sha)),
                ("head".into(), PyJson::str(&sha)),
                ("base_tree".into(), PyJson::str(&prev_tree)),
                ("tree".into(), PyJson::str(&tree)),
                ("verdict".into(), PyJson::str("PASS")),
                ("reds".into(), PyJson::Array(Vec::new())),
                ("modules".into(), PyJson::Array(vec![PyJson::str("m1")])),
                ("ran".into(), PyJson::Array(vec![PyJson::str("m1")])),
                ("at".into(), PyJson::int(at)),
            ];
            let digest = sha256_hex(pyjson::dumps_canon(&PyJson::Object(pairs.clone())).as_bytes());
            pairs.push(("mac".into(), PyJson::str(&hmac_sha256_hex(key, digest.as_bytes()))));
            fs::write(verdicts.join(format!("{sha}.json")), pyjson::dumps_spaced_utf8(&PyJson::Object(pairs))).unwrap();
            lands.push(json!({"sha": sha, "at": at, "subject": format!("c{i}")}));
            prev_sha = sha;
            prev_tree = tree;
        }
        fs::write(
            global.join(".state/trunk-lands/demo.json"),
            json!({"v": 1, "root": repo.to_str().unwrap(), "lands": lands}).to_string(),
        )
        .unwrap();

        let store = BackingStore::new(estate.clone(), ReadLimits::from_settings(&crate::settings::ConsoleSettings::default())).with_global_root(global);
        let b0 = SIGNING_LANDS_BATCH_CALLS.with(std::cell::Cell::get);
        let doc = signing_lands(&store);
        let b1 = SIGNING_LANDS_BATCH_CALLS.with(std::cell::Cell::get);
        assert_eq!(doc["state"].as_str(), Some("ok"), "{doc}");
        let rows = doc["rows"].as_array().expect("rows");
        assert_eq!(rows.len(), 8);
        assert!(rows.iter().all(|r| r["state"].as_str() == Some("unaltered")), "{rows:?}");
        assert_eq!(
            b1 - b0,
            1,
            "8 lands in one repo must issue 1 batched read_batch call, not 8"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// "Merge remote-tracking branch ..." names no change: the line says the newest one the merge brought in.
    #[test]
    fn a_bare_merge_is_said_by_the_newest_change_it_brought_in() {
        let root = std::env::temp_dir().join(format!("fleet-merge-subject-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&root).args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"]).args(args);
            for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"] { cmd.env_remove(k); }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        let commit = |said: &str| { git(&["commit", "-q", "--allow-empty", "-m", said]); git(&["rev-parse", "HEAD"]) };
        let base = commit("the first");
        commit("fix(a): an older change");
        let side = commit("fix(b): the newest change");
        let merge = |said: &str| git(&["commit-tree", "HEAD^{tree}", "-p", &base, "-p", &side, "-m", said]);
        let (bare, named) = (merge("land Merge remote-tracking branch 'origin/main' into lane/x"), merge("land feat(c): a merge that names itself"));
        let said = commit_subjects(&root.join(".git"), &[&bare, &named]);
        let of = |sha: &str| said.iter().find(|(s, _)| s == sha).map(|(_, said)| said.as_str());
        assert_eq!((of(&bare), of(&named)), (Some("fix(b): the newest change"), Some("land feat(c): a merge that names itself")), "{said:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_transcript_tail_joins_short_plain_file_with_packed_prefix() {
        let root = std::env::temp_dir().join(format!("fleet-console-loop-joined-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let plain = root.join("sess-joined.jsonl");
        let packed = root.join("sess-joined.jsonl.zst");
        let old = b"{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":12345}}}\n";
        let head = (u32::try_from(old.len()).unwrap() << 3 | 1).to_le_bytes();
        let frame = [&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38], &head[..3], old.as_slice()].concat();
        fs::write(&packed, &frame).unwrap();
        let newer = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"after pack\"}}\n";
        fs::write(&plain, newer).unwrap();

        let (total, start, buf) = read_transcript_tail(&plain, 65_536).unwrap();
        let expected = [old.as_slice(), newer.as_slice()].concat();
        assert_eq!((total, start, buf.as_ref()), (expected.len() as u64, 0, expected.as_slice()));

        // An unfinished plain copy longer than the cap is not the transcript's end.
        fs::write(&plain, &old[..60]).unwrap();
        let (total, start, buf) = read_transcript_tail(&plain, 20).unwrap();
        assert_eq!((total, start, buf.as_ref()), (old.len() as u64, old.len() as u64 - 20, &old[old.len() - 20..]));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trunk_lands_and_newest_land_by_repo_hit_cache_across_warm_builds() {
        let root = std::env::temp_dir().join(format!("g5-console-trunklands-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let estate = root.join("estate");
        let global = root.join("global");
        let trunk_dir = global.join(".state/trunk-lands");
        fs::create_dir_all(&estate).unwrap();
        fs::create_dir_all(&trunk_dir).unwrap();

        let pad = "s".repeat(380);
        let make_doc = |repo: &str, count: usize, base_at: i64, seed: usize| {
            let lands: Vec<Value> = (0..count)
                .map(|i| {
                    json!({
                        "sha": format!("{:08x}{:032x}", seed, i + 1),
                        "at": base_at + i as i64,
                        "subject": format!("land {i} {pad}"),
                    })
                })
                .collect();
            json!({"v": 1, "root": format!("/tmp/{repo}"), "lands": lands}).to_string()
        };
        let files = [
            (trunk_dir.join("demo-a.json"), "demo-a", 1usize),
            (trunk_dir.join("demo-b.json"), "demo-b", 2usize),
            (trunk_dir.join("demo-c.json"), "demo-c", 3usize),
        ];
        let mut total_len = 0u64;
        for (path, repo, seed) in &files {
            fs::write(path, make_doc(repo, 700, 1_760_000_000, *seed)).unwrap();
            total_len += fs::metadata(path).unwrap().len();
        }
        assert!(total_len > 900_000, "fixture too small: {total_len}");
        // Advance the test clock past the 2 s racy-clean window so both mtime and ctime settle.
        let settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let store = BackingStore::new(estate, ReadLimits::from_settings(&crate::settings::ConsoleSettings::default()))
            .with_global_root(global);
        let cold_newest = newest_land_by_repo(&store).expect("cold newest");
        let cold_entries = land_entries(&store, None).expect("cold entries");
        assert_eq!(cold_newest.get("demo-a").copied(), Some(1_760_000_699));
        assert_eq!(cold_entries.entries.len(), 2100);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(newest_land_by_repo(&store).expect("warm newest"), cold_newest);
            let lr = land_entries(&store, None).expect("warm entries");
            assert_eq!(lr.entries.len(), 2100);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "10 warm trunk-lands / newest_land_by_repo calls over {total_len}-byte dir read {warm_rchar} B (must be < 64 KiB)"
        );

        // Mutating one trunk-lands file must immediately invalidate both caches.
        drop(settled);
        fs::write(&files[0].0, make_doc("demo-a", 701, 1_760_000_000, 1)).unwrap();
        let updated_newest = newest_land_by_repo(&store).expect("updated newest");
        let updated_entries = land_entries(&store, None).expect("updated entries");
        assert_eq!(updated_newest.get("demo-a").copied(), Some(1_760_000_700));
        assert_eq!(updated_entries.entries.len(), 2101);

        let _ = fs::remove_dir_all(&root);
    }

    /// danger: false-green: recount_pulse_lands replaces a held Pulse's lands payload once the landing log
    /// finishes reading, so any stale STILL_READING source report must also be cleared.
    #[test]
    fn recount_pulse_lands_drops_stale_still_reading_source_once_lands_read() {
        let root = std::env::temp_dir().join(format!("fleet-recount-pulse-{}", std::process::id()));
        let estate = root.join("estate");
        let global = root.join("_global");
        let trunk_dir = global.join(".state/trunk-lands");
        fs::create_dir_all(&trunk_dir).unwrap();
        fs::create_dir_all(&estate).unwrap();
        let now_s = now_unix_f64() as i64 - 60;
        let doc = json!({"v": 1, "root": "/tmp/demo", "lands": [{"sha": "0123456789abcdef0123456789abcdef01234567", "at": now_s, "subject": "land 1"}]});
        fs::write(trunk_dir.join("demo.json"), doc.to_string()).unwrap();
        let store = BackingStore::new(estate, ReadLimits::from_settings(&crate::settings::ConsoleSettings::default()))
            .with_global_root(global.clone());
        let sources = vec![
            SourceReport::ready("nodes", &global.join("capacity.json"), true, 2),
            SourceReport::unknown("landing log", &global.join("land"), true, crate::engine_lands::STILL_READING),
        ];
        let snap = json!({"lands": {"state": "UNKNOWN", "pending": true, "why": crate::engine_lands::STILL_READING}});
        let mut held: crate::cache::Held = PageData::ready(sources, Map::from_iter([("rows".into(), Value::Array(vec![snap]))])).into();
        recount_pulse_lands(&mut held, &store);
        let lands = &held.facts["rows"][0]["lands"];
        assert_eq!(lands["state"], "ok", "{lands}");
        assert!(
            !held.sources.iter().any(|s| s.why.as_deref() == Some(crate::engine_lands::STILL_READING)),
            "stale STILL_READING source remained after recount: {:?}",
            held.sources
        );
        let _ = fs::remove_dir_all(&root);
    }
}
