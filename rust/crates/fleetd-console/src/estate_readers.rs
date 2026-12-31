//! Estate-layout readers for real hub directories (`<home>/.fleet/_global/`,
//! `<home>/.fleet/_global/.state/`, `<home>/.fleet/_global/fleetd-front/`, `<home>/.cache/fleet/`).
//!
//! Most readers check their legacy/fixture path first. Landed prefers pushed heads and trunk
//! records over the legacy export. All use `BackingStore`'s bounded, symlink-safe (`open_no_follow`)
//! primitives. Missing files stay `UNKNOWN` — nothing invents empty data or reads `$HOME` outside
//! the bound estate hierarchy.

use crate::backing::{
    open_read, read_bounded_text, read_json_dir_named,
    read_json_document, read_jsonl_tail, settled_dir_stamp, settled_file_stamp, BackingStore,
    FileStamp, PageData, ReadError, SourceReport,
};
use crate::byte_cache::ByteCache;
use crate::owner_reads::{toggle_rows, TOGGLES};
use fleetd_bones::settings::NO_FAB;
use fleetd_infra::filecache::AppendProbe;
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

pub(crate) fn unknown_doc(name: &str, path: &Path, err: &ReadError) -> PageData { PageData::unknown(SourceReport::unknown(name, path, true, err.to_string())) }
/// A fresh install has no producer output yet: the page says in plain words what is missing and what fills it,
/// never a bare "not found" (README hole 5).
/// What it says where fab was never set up.
const NO_ROOT: &str = "fab, which runs fleet's builds and jobs, is not set up on this computer, so its machines and jobs are not known";
/// What it says where no machine has written its meter; Home's Nodes tile knows it by this.
pub(crate) const NO_MACHINES_YET: &str = "no machines yet — one appears here once an agent has run";
fn missing_doc(name: &str, path: &Path, why: &str) -> PageData { PageData::unknown(SourceReport::unknown(name, path, true, why)) }
fn unknown_fact(name: &str, path: &Path, err: &ReadError, key: &str) -> PageData { let mut d = unknown_doc(name, path, err); d.facts.insert(key.into(), Value::Null); d }
fn ready_fact(name: &str, path: &Path, bytes: u64, key: &str, val: Value) -> PageData { PageData::ready(vec![SourceReport::ready(name, path, true, bytes)], Map::from_iter([(key.into(), val)])) }
pub(crate) fn ready_doc(name: &str, path: &Path, bytes: u64, doc: Value) -> PageData { ready_fact(name, path, bytes, "document", doc) }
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
    #[serde(default, deserialize_with = "opt_str")] id: String,
    #[serde(default, deserialize_with = "opt_str")] title: String,
    #[serde(default, deserialize_with = "opt_str")] priority: String, #[serde(default, deserialize_with = "opt_str")] project: String,
    #[serde(default, deserialize_with = "opt_str")] about: String, #[serde(default, deserialize_with = "opt_str")] state: String,
    /// A routed row's word for its state: it carries no `state`.
    #[serde(default, deserialize_with = "opt_str")] status: String,
    #[serde(default, deserialize_with = "opt_str")] next: String,
}

/// The follow fold's warm state: the file's [`FileStamp`] at the read, `offset` the file position its
/// committed rows reach (the last complete line's end — a trailing partial line is shown but never
/// folded), and the [`AppendProbe`] proving `[0..offset]` still intact before an incremental read.
#[derive(Default, Debug)]
pub(crate) struct FollowCache { path: PathBuf, stamp: FileStamp, offset: u64, probe: AppendProbe, rows: BTreeMap<String, FollowRow> }

fn apply_follow(map: &mut BTreeMap<String, FollowRow>, ops: Vec<(String, Option<FollowRow>)>) -> Result<(), ReadError> {
    for (id, row) in ops {
        if let Some(r) = row {
            if !map.contains_key(&id) && map.len() >= FOLLOW_ROWS_MAX { return Err(ReadError::TooLarge); }
            map.insert(id, r);
        } else { map.remove(&id); }
    }
    Ok(())
}

/// native-only: a page of a console no task fold is bound to; the live one reads `Tasks` first
fn follow_latest(store: &BackingStore) -> Result<(PathBuf, Vec<FollowRow>, u64), ReadError> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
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
            if !is_closed(&row.state) {
                rows.push(row);
            }
        }
        return Ok((path, rows, meta.len()));
    }
    // Single-flight fallback for standalone/unbound BackingStore instances: concurrent `/plan`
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
    let stamp = FileStamp::from_meta(&meta);
    let len = stamp.len;
    let seek_from = {
        let c = store.follow_cache().lock().unwrap_or_else(|p| p.into_inner());
        let same = c.path == path && c.stamp.dev == stamp.dev && c.stamp.ino == stamp.ino;
        if same && c.stamp == stamp && c.offset == len { return Ok((path, c.rows.values().cloned().collect(), len)); }
        // An incremental read only on a file that provably kept its committed prefix: the shared
        // append probe's head+tail fingerprint, the same check every other tail reader makes.
        if same && c.offset < len && c.probe.prefix_matches(&mut file, stamp) { c.offset } else { 0 }
    };
    // Always seek: `prefix_matches` leaves the cursor at the old committed offset whether it proved
    // the prefix or not, so a same-inode rewrite (probe fails, `seek_from` 0) must seek back to 0 —
    // `seek_from > 0` alone would resume the "full" re-read mid-file and drop every row before it.
    file.seek(SeekFrom::Start(seek_from)).map_err(|e| ReadError::Io(e.to_string()))?;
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
        let keep = !is_closed(&row.state);
        if complete { delta.push((row.id.clone(), keep.then_some(row))); } else { extra.push((row.id.clone(), keep.then_some(row))); }
    }
    // The probe of what this read committed, captured beside the stamp it read under; a capture that
    // fails leaves an empty probe, which simply never verifies — the next read goes full, as before.
    let mut file = rdr.into_inner();
    let probe = AppendProbe::capture(&mut file, stamp, committed).unwrap_or_default();
    let mut c = store.follow_cache().lock().unwrap_or_else(|p| p.into_inner());
    let same = c.path == path && c.stamp.dev == stamp.dev && c.stamp.ino == stamp.ino;
    let mut out = if seek_from == 0 {
        let mut next = BTreeMap::new();
        apply_follow(&mut next, delta)?;
        let snap = next.clone();
        if !(same && c.offset > committed) { *c = FollowCache { path: path.clone(), stamp, offset: committed, probe, rows: next }; }
        snap
    } else {
        if same && c.offset == seek_from {
            let mut next = c.rows.clone();
            apply_follow(&mut next, delta)?;
            (c.rows, c.offset, c.stamp, c.probe) = (next, committed, stamp, probe);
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
        "actuators" => read_actuators(store),
        "planner read-out" => read_plan(store, path),
        "accounts" => read_quota(store, path),
        "session catalog" => read_sessions(store, path),
        "fire record" => read_fire(store, path),
        "configs" => read_configs(store, path),
        "models" => read_models(store, path),
        _ => doc_or(store, name, path, |p| unknown_doc(name, p, &ReadError::NotFound)),
    }
}

/// Dispatch JSONL-shaped pages by source name (`BackingStore::read_jsonl_page`).
pub(crate) fn read_jsonl_named(store: &BackingStore, name: &str, path: PathBuf) -> PageData {
    match name {
        "land ledger" => read_landed(store, path),
        // A morning trend nobody has written yet is a page with no rows, not a fault.
        "morning satisfaction" => {
            let written = mtime_s(&path);
            let mut data = rows_or(store, name, path, |p| ready_rows(name, p, 0, Vec::new()));
            data.facts.insert("written_s".into(), json!(written));
            data
        }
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
            if rows.is_empty() {
                return ready_doc("burndown", &days, bytes, json!({"state": "empty", "hours": 72, "open_now": 0}));
            }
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
        Ok(_) => ready_doc("burndown", &days, 0, json!({"state": "empty", "hours": 72, "open_now": 0})),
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

pub(crate) fn lane_worktrees_status(store: &BackingStore, path: &str) -> (Option<u64>, Option<&'static str>) {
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
                if let Some(root) = doc.as_object_mut() {
                    root.insert("projects".into(), Value::Array(list));
                    root.insert("read_at".into(), json!(now_unix_f64()));
                }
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
                    return with_vitals(store, ready_doc("fab capacity", &call, bytes, finish(json!({"at": at, "basis": "fab", "nodes": nodes, "drive_wear": doc["drive_wear"]}))));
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
    let mut row = keep(n, &[
        "host", "state", "executor", "online_cpus", "probe_error", "roles", "holds", "held",
        "power_bound", "gate_admission", "load_source", "off", "drive_wear",
    ]);
    row["budget_cores"] = budget_for(free, f64_field(n, "budget_cores"));
    row["free"] = json!({"cores": free});
    row["running"] = keep(&n["running"], &["jobs", "claimed_cores", "busy_cores", "busy_unread"]);
    row["probe"] = keep(&n["probe"], &[
        "load", "stale_s", "measured_idle_pct", "cpu_pressure_pct",
        "io_pressure_pct", "memory_pressure_pct", "stalled",
        "sampled_at",
    ]);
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

/// An argv setting of the estate's settings document, as `fleet settings get` answers it.
fn argv_setting(doc: &Value, key: &str) -> Vec<String> {
    fleetd_infra::settings_read::ShippedSettings::with(doc.as_object().cloned().unwrap_or_default()).words(key)
}

/// Timeout in seconds for fab capacity queries run by the console Nodes reader.
const FAB_TIMEOUT_S: f64 = 10.0;

/// The fab client call the Nodes reader runs: `stack.fab.capacity_argv` from the estate's
/// settings, else the shipped catalog default (fab capacity --json), bounded by [`FAB_TIMEOUT_S`].
fn capacity_call(store: &BackingStore) -> (Vec<String>, f64) {
    let settings_doc = opt_doc(store, &store.global_path("settings.json")).ok().flatten().map(|(s, _)| s).unwrap_or(Value::Null);
    let argv = argv_setting(&settings_doc, "stack.fab.capacity_argv");
    (argv, FAB_TIMEOUT_S)
}

/// Run the capacity argv bounded in time and bytes; its why when it could not run, failed or timed out.
fn run_capacity_argv(argv: &[String], timeout_s: f64) -> Result<Vec<u8>, String> {
    let Some((bin, args)) = argv.split_first() else { return Err("stack.fab.capacity_argv is empty, so no fab call to read the queue".into()) };
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args);
    let shown = argv.join(" ");
    match fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout_s), 4 << 20) {
        Err(e) => Err(format!("`{shown}` could not run: {e}")),
        Ok(g) if !g.finished() => Err(format!("`{shown}` gave no answer in {timeout_s}s")),
        Ok(g) if !g.ok() => {
            let said = if g.err.is_empty() { String::from_utf8_lossy(&g.out).into_owned() } else { String::from_utf8_lossy(&g.err).into_owned() };
            let first = said.trim().lines().next().unwrap_or("").chars().take(200).collect::<String>();
            Err(format!("`{shown}` exited {}: {first}", g.code().map_or("?".into(), |c| c.to_string())))
        }
        Ok(g) => Ok(g.out),
    }
}

/// The page asks fab for its bookings at most this often: the answer is large.
const CARD_BOOKINGS_TTL: Duration = Duration::from_secs(300);
/// The last answer and when it was asked for; one that did not read is held as long.
pub(crate) type CardBookings = Mutex<Option<(std::time::Instant, Result<Arc<Value>, String>)>>;

/// fab's bookings for the Machines page's trial lines, in one question (`node.holds`): those ended in the last 168
/// hours, those in force and those for a later hour. Asked through the capacity call's own fab client.
pub(crate) fn card_bookings(store: &BackingStore, held: &CardBookings) -> Result<Arc<Value>, String> {
    if fab_off(store) { return Err(NO_FAB.into()); }
    let mut held = held.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, answer)) = held.as_ref().filter(|(at, _)| at.elapsed() < CARD_BOOKINGS_TTL) { return answer.clone(); }
    let (capacity, timeout_s) = capacity_call(store);
    let argv: Vec<String> = capacity.first().into_iter().cloned().chain(["book", "list", "--ended", "--hours", "168", "--json"].map(str::to_owned)).collect();
    let answer = match capacity.is_empty() {
        true => Err("stack.fab.capacity_argv is empty, so no fab client to ask".to_owned()),
        false => run_capacity_argv(&argv, timeout_s).map_err(|_| "the build runner did not answer".to_owned()).and_then(|out| {
            serde_json::from_slice::<Value>(&out).ok().filter(|v| ["ended", "holds", "planned"].iter().all(|k| v[*k].is_array())).map(Arc::new)
                .ok_or_else(|| "the build runner answered no list of bookings".to_owned())
        }),
    };
    *held = Some((std::time::Instant::now(), answer.clone()));
    answer
}

/// One card's trial time, and the start of the next one booked for it.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct CardTrial { pub(crate) today_s: i64, pub(crate) week_s: i64, pub(crate) next: Option<i64> }

/// The cards a booking's purpose puts on trial: those its `cards=` words name, none for a booking that is no trial.
/// Not a trial, by the purpose's words and nothing else: serving people (it begins `coding:` or `Genie`), the landing
/// system's load test and the release walk.
fn trial_cards(purpose: &str) -> Vec<&str> {
    let said = purpose.split_whitespace().filter(|w| !w.starts_with("cards=")).collect::<Vec<_>>().join(" ").to_lowercase();
    if ["coding:", "genie"].iter().any(|w| said.starts_with(w)) || ["load test", "release walk"].iter().any(|w| said.contains(w)) { return Vec::new(); }
    // A name is drawn for a visitor too, so only what reads as a card's name is one: it carries a number, as no "none" does.
    let named = |c: &&str| c.bytes().any(|b| b.is_ascii_digit()) && c.len() <= 32 && c.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch));
    purpose.split_whitespace().filter_map(|w| w.strip_prefix("cards=")).flat_map(|list| list.split(',')).filter(named).collect()
}

/// Each (box, card)'s trial time since `midnight` and over the 168 hours before `now`: the whole of every hold, one still
/// running up to `now`, two holds of one card at one time counted once.
pub(crate) fn card_trials(reply: &Value, now: i64, midnight: i64) -> BTreeMap<(String, String), CardTrial> {
    let week = now - 168 * 3600;
    let mut spans: BTreeMap<(String, String), Vec<(i64, i64)>> = BTreeMap::new();
    let mut out: BTreeMap<(String, String), CardTrial> = BTreeMap::new();
    for list in ["ended", "holds", "planned"] {
        for row in reply[list].as_array().into_iter().flatten() {
            let book = &row["book"];
            let (Some(node), Some(at)) = (row["node"].as_str().or_else(|| row["host"].as_str()), book["at"].as_i64()) else { continue };
            for card in trial_cards(book["purpose"].as_str().unwrap_or_default()) {
                let key = (node.to_owned(), card.to_owned());
                if list == "planned" {
                    if at > now { let next = &mut out.entry(key).or_default().next; *next = Some(next.map_or(at, |n| n.min(at))); }
                    continue;
                }
                let end = if list == "holds" { Some(now) } else { row["ended_at"].as_i64() };
                if let Some((from, to)) = end.map(|end| (at.max(week), end.min(now))).filter(|(from, to)| to > from) { spans.entry(key).or_default().push((from, to)); }
            }
        }
    }
    // One card booked under two names of one box ("rtx3090ti" beside "3090ti") is one card.
    let short = |(node, card): &(String, String)| Some((node.clone(), card.strip_prefix("rtx")?.trim_start_matches('-').to_owned()));
    let twice: Vec<_> = spans.keys().chain(out.keys()).filter_map(|k| short(k).filter(|s| spans.contains_key(s) || out.contains_key(s)).map(|s| (k.clone(), s))).collect();
    for (long, short) in twice {
        if let Some(more) = spans.remove(&long) { spans.entry(short.clone()).or_default().extend(more); }
        if let Some(at) = out.remove(&long).and_then(|t| t.next) { let next = &mut out.entry(short).or_default().next; *next = Some(next.map_or(at, |n| n.min(at))); }
    }
    for (key, mut held) in spans {
        held.sort_unstable();
        let trial = out.entry(key).or_default();
        let mut counted = week;
        for (from, to) in held {
            let from = from.max(counted);
            trial.week_s += (to - from).max(0);
            trial.today_s += (to - from.max(midnight)).max(0);
            counted = counted.max(to);
        }
    }
    out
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
    if let Some(md) = read_constitution_md(store) { data.facts.insert("constitution_md".into(), Value::String(md)); }
    data
}

/// Bounded read of live CONSTITUTION.md (release docs first, then repo checkout) for /rainbow-compact.
fn read_constitution_md(store: &BackingStore) -> Option<String> {
    let mut paths = Vec::new();
    if let Some(live) = crate::console_follow::live_release_dir(&store.global_dir().join("artifacts/fleet")) {
        paths.push(live.join("docs/fleet/CONSTITUTION.md"));
    }
    paths.push(store.root().join("docs/fleet/CONSTITUTION.md"));
    for path in paths {
        if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(&path, 65_536, false) {
            if let Ok(text) = String::from_utf8(bytes) {
                if !text.trim().is_empty() { return Some(text); }
            }
        }
    }
    None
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

/// The census argv the Rainbow Compact and Guards readers run (`fleet friction --days 7 --json`,
/// overridable in-process via `ConsoleSettings::friction_argv` for tests), bounded at 30 s — the
/// live census answers in under a second; the bound is for a cold ledger, never a hang.
pub(crate) fn compact_call(store: &BackingStore) -> (Vec<String>, f64) {
    (store.settings().friction_argv.clone(), 30.0)
}

/// The census document and its size, or in plain words why there is none. The front answers its own `fleet` in process:
/// a `fleet` child of the resident holds no seat key, and the verb refuses a caller without one. Any other argv is run,
/// bounded in time and bytes. What the call itself said stays off the page: it can name a key's place.
fn compact_census(argv: &[String], timeout_s: f64, op: Option<&crate::live::LocalOp>) -> Result<(Value, u64), String> {
    let Some((bin, args)) = argv.split_first() else { return Err("the friction census argv is empty, so there is no census to ask".into()) };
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

pub(crate) type Census = Result<(Value, u64), String>;

/// A held census older than this is waited for anew: a week's counts may lag a few looks, not an afternoon.
const CENSUS_OLD_S: u64 = 3600;

/// The census for one Guards draw. The verb reads the whole first hour of its seven days again on every call, so a
/// draw takes the last answer and the next one is made beside it. A draw waits only where none is held, or the held
/// one failed or is old.
fn held_census(held: &crate::cache::Kept<Census>, fresh_s: f64, argv: &[String], timeout_s: f64, op: Option<&crate::live::LocalOp>) -> Census {
    let good = |c: &Census| c.as_ref().is_ok_and(|(doc, _)| doc.get("unreadable").is_none());
    let fresh = fresh_s.min(CENSUS_OLD_S as f64);
    let read = || {
        let (argv, op) = (argv.to_vec(), op.cloned());
        move || compact_census(&argv, timeout_s, op.as_ref())
    };
    let now = std::time::Instant::now();
    if let Some((census, age)) = held.read_when(fresh, good, Some(now), read()) {
        if age < CENSUS_OLD_S && good(&census) { return census; }
    }
    let by = now + fleetd_infra::time::safe_duration_secs(timeout_s);
    held.read_when(fresh, good, Some(by), read())
        .filter(|(_, age)| *age < CENSUS_OLD_S)
        .map_or_else(|| Err(format!("the census of refusals gave no answer in {timeout_s} seconds")), |(census, _)| census)
}

/// The Guards page's read: the same weekly census the Rainbow Compact reads, what `judge.guard_modes` holds, and the
/// rules another setting already has off (`judge.rungs`, pieces/off.json).
pub(crate) fn read_guards(store: &BackingStore, decisions: Option<&crate::decisions::DecisionStore>, op: Option<&crate::live::LocalOp>, held: Option<(&crate::cache::Kept<Census>, f64)>) -> PageData {
    let (argv, timeout_s) = compact_call(store);
    let call = PathBuf::from(argv.join(" "));
    let census = match held {
        Some((held, fresh_s)) => held_census(held, fresh_s, &argv, timeout_s, op),
        None => compact_census(&argv, timeout_s, op),
    };
    let (mut doc, bytes) = match census {
        Ok((census, bytes)) => {
            let why = census.get("unreadable").and_then(Value::as_str).map(|_| "the record of refusals does not read");
            let doc = match why {
                Some(why) => json!({"why": why}),
                None => json!({"checks": census["checks"], "total": census["total"]}),
            };
            (doc, bytes)
        }
        Err(why) => (json!({"why": why}), 0),
    };
    let map = |name: &str| opt_doc(store, &store.global_path(name)).ok().flatten().and_then(|(d, _)| d.as_object().cloned()).unwrap_or_default();
    let mut settings = map("settings.json");
    fleetd_infra::settings_keyed::merge_shipped(&mut settings, fleetd_infra::settings_read::shipped_fleet_json());
    let on = settings.get("judge.rungs").and_then(Value::as_array);
    let off = map("pieces/off.json");
    let elsewhere: Vec<String> = fleetd_store::settings::rungs::shipped_rule_ids().into_iter()
        .filter(|id| off.contains_key(id) || on.is_some_and(|on| !on.iter().any(|v| v.as_str() == Some(id.as_str()))))
        .collect();
    doc["turn"] = settings.get(crate::guards_page::TURN_KEY).cloned().unwrap_or(Value::Null);
    doc["guest"] = settings.get(crate::guards_page::GUEST_KEY).cloned().unwrap_or(Value::Null);
    doc["grant_scope"] = settings.get(crate::guards_page::GRANT_SCOPE_KEY).cloned().unwrap_or(Value::Null);
    let product = decisions.and_then(|d| crate::owner_writes::settings_product(d).ok());
    let value = |key| product.as_ref().and_then(|p| crate::guards_page::key_value(p, key)).or_else(|| settings.get(key).cloned());
    doc["paths"] = value(crate::guards_page::PATHS_KEY).unwrap_or(Value::Null);
    doc["members"] = Value::Array(crate::guards_page::read_members(decisions.map_or(&store.global_dir(), |d| d.state_root()), &store.global_dir(), &decisions.map(|d| d.own_home.clone()).unwrap_or_default(), value(crate::guards_page::JOIN_KEY).as_ref(), value(crate::guards_page::MEMBERS_KEY).as_ref()));
    // The lists are read only where something would go through them.
    let noted = |row: &&mut Value| row["notes"].is_string();
    if doc["members"].as_array().is_some_and(|rows| rows.iter().any(|row| row["notes"].is_string())) {
        let missing: Vec<String> = decisions.map(|d| d.private_lists_missing()).unwrap_or_default().into_iter().map(|name| store.global_path(name).display().to_string()).collect();
        doc["members"].as_array_mut().into_iter().flatten().filter(noted).for_each(|row| row["unchecked"] = json!(missing));
    }
    doc["visitors"] = value(crate::people::KEY).unwrap_or(Value::Null);
    doc["answers"] = value(fleetd_chat::owner_cards::PEOPLE_ANSWER).unwrap_or(Value::Null);
    doc["looks"] = Value::Array(crate::guards_page::read_looks(&store.global_dir(), value(crate::guards_page::JOIN_KEY).as_ref(), value(fleetd_line::LOOK_KEY).as_ref()));
    doc["own_talk"] = Value::Array(crate::guards_page::read_own_talk(&store.global_dir(), value(crate::guards_page::JOIN_KEY).as_ref(), value(fleetd_line::OWN_TALK_KEY).as_ref()));
    doc["sign_in"] = Value::Array(crate::linked::rows(&store.global_dir(), value(crate::guards_page::JOIN_KEY).as_ref(), value(crate::linked::KEY).as_ref()));
    let end = |key| product.as_ref().and_then(|p| crate::guards_page::key_end(p, key));
    doc["ends"] = json!({"modes": end(fleetd_infra::guardmodes::KEY), "turn": end(crate::guards_page::TURN_KEY), "guest": end(crate::guards_page::GUEST_KEY), "machines": end(crate::guards_page::HOSTS_KEY), "grant_scope": end(crate::guards_page::GRANT_SCOPE_KEY), "members": end(crate::guards_page::MEMBERS_KEY), "answers": end(fleetd_chat::owner_cards::PEOPLE_ANSWER), "looks": end(fleetd_line::LOOK_KEY), "own_talk": end(fleetd_line::OWN_TALK_KEY), "sign_in": end(crate::linked::KEY), "visitors": end(crate::people::KEY), "paths": end(crate::guards_page::PATHS_KEY), "trust": end(fleetd_seats::cliprompt::KEY)});
    doc["trust"] = crate::guards_page::read_trust(product.as_ref());
    doc["machines"] = Value::Array(crate::guards_page::read_machines(&store.global_dir(), settings.get(crate::guards_page::HOSTS_KEY)));
    doc["outward"] = decisions.map_or_else(|| Value::from("this door has no card record"), |d| crate::outward::read(d).map_or_else(Value::from, Value::from));
    doc["store_edits"] = Value::Array(crate::guards_page::read_store_edits(&store.global_dir()));
    doc["modes"] = settings.get(fleetd_infra::guardmodes::KEY).cloned().unwrap_or_else(|| json!({}));
    doc["elsewhere"] = json!(elsewhere);
    ready_doc("fleet friction", &call, bytes, doc)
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

/// The vitals pass reads the disks: the fleet-vitals-collect timer (120s), or `fleet vitals collect`.
pub(crate) const NO_DISKS_READ: &str = "No computer's disks have been read yet. Fleet reads them every two minutes once that is installed; to read them now, run: fleet vitals collect";

fn read_drives(store: &BackingStore, primary: PathBuf) -> PageData {
    doc_or(store, "vitals", primary, |p| {
        let pack_vitals = crate::node_history::dir(store.settings()).join("vitals.json");
        let cpath = match store.user_cache_fleet().map(|d| d.join("vitals.json")) {
            Some(fp) if fp.exists() => fp,
            Some(_) if pack_vitals.exists() => pack_vitals.clone(),
            Some(fp) => fp,
            None if pack_vitals.exists() => pack_vitals.clone(),
            None => return missing_doc("vitals", p, NO_DISKS_READ),
        };
        let (dmap, cleaners, cloud_drives) = read_drive_extras(store, &pack_vitals);
        let home = store.user_home();
        match read_json_document(&cpath, store.limits().max_json_document_bytes) {
            Ok((doc, bytes)) if doc.get("boxes").is_some() => ready_doc("vitals", &cpath, bytes, doc),
            Ok((doc, bytes)) => {
                let Some(raw_nodes) = doc.get("nodes").and_then(Value::as_array) else { return unknown_doc("vitals", &cpath, &ReadError::Shape("missing nodes array".into())); };
                let stale_after_s = fleetd_infra::VITALS_STALE_AFTER_S;
                let generated = sv(&doc, "generated");
                let age = fleetd_infra::time::UtcTimestamp::parse_rfc3339(generated).zip(fleetd_infra::time::UtcTimestamp::now()).map(|(g, n)| n.as_unix_f64() - g.as_unix_f64());
                let (mut named, mut boxes) = (BTreeSet::new(), Vec::new());
                for n in raw_nodes {
                    let host = sv(n, "host");
                    if host.is_empty() { continue; }
                    named.insert(host.to_owned());
                    let m_info = dmap.get("machines").and_then(|m| m.get(host));
                    let m_drives = m_info.and_then(|m| m.get("drives")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
                    let mut disks: Vec<(String, Value)> = n["disks"].as_array().into_iter().flatten().filter_map(|dk| {
                        let mount = sv(dk, "mount");
                        if DRIVES_SKIP_PREFIXES.iter().any(|pref| mount.starts_with(pref)) { return None; }
                        let matched = m_drives.iter().find(|md| mount_matches(sv(md, "mount"), mount));
                        let ro = dk["ro"].as_bool().unwrap_or(false) || sv(dk, "opts").split(',').any(|o| o == "ro");
                        Some((mount.to_owned(), json!({
                            "mount": mount, "source": sv(dk, "source"), "fs_type": sv2(dk, "fs_type", "fstype"),
                            "used_pct": dk.get("used_pct").map_or(0, parse_drive_pct), "excluded": dk["excluded"].as_bool().unwrap_or(false),
                            "note": sv(dk, "note"), "ro": ro,
                            "drive_role": matched.map_or("", |md| sv(md, "role")), "fence": matched.map_or("", |md| sv(md, "fence")),
                        })))
                    }).collect();
                    disks.sort_by(|a, b| (a.0 != "/", &a.0).cmp(&(b.0 != "/", &b.0)));
                    let mut contents: Vec<Value> = Vec::new();
                    for md in m_drives {
                        for c in md["contents"].as_array().into_iter().flatten() {
                            let cls = sv(c, "class");
                            let chk = cleaners.get(&(host.to_owned(), cls.to_owned()));
                            contents.push(json!({
                                "mount": sv(md, "mount"), "class": cls, "gb": c.get("gb").cloned().unwrap_or(Value::Null),
                                "owner": sv(c, "owner"), "copy": sv(c, "copy"),
                                "cleaner": chk.and_then(|r| r.get("cleaner")).and_then(Value::as_str).unwrap_or_else(|| sv(c, "cleaner")),
                                "status": chk.and_then(|r| r.get("status")).and_then(Value::as_str).unwrap_or(""),
                            }));
                        }
                    }
                    let hw = home.as_deref().and_then(|h| read_hw_vitals_host(h, host));
                    boxes.push(json!({
                        "host": host, "drives": n["drives"], "drives_read": n["drives_read"], "drives_said": n["drives_said"],
                        "disks": disks.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
                        "gpu_cards": n.get("gpu_cards").cloned().unwrap_or_else(|| json!([])),
                        "card_booking": n.get("card_booking").cloned().unwrap_or(Value::Null),
                        "gpu": n.get("gpu").cloned().unwrap_or(Value::Null),
                        "hw": hw, "map_note": m_info.map_or("", |m| sv(m, "note")), "contents": contents,
                    }));
                }
                // Boxes only the vitals.devices TOML names: what it says they hold, until a pass reads them.
                for b in doc["declared"].as_array().into_iter().flatten() { boxes.push(json!({"host": sv(b, "host"), "drives_said": b["drives_said"], "disks": []})); }
                let (mut seen_unread, mut unread_fab) = (BTreeSet::new(), Vec::new());
                for host in doc["fab_nodes"].as_array().into_iter().flatten().map(|r| sv(r, "host")).filter(|h| !h.is_empty() && !named.contains(*h)) {
                    if seen_unread.insert(host.to_owned()) { unread_fab.push(Value::String(host.to_owned())); }
                }
                let clouds = if !cloud_drives.is_empty() { cloud_drives } else { doc["cloud_drives"].as_array().cloned().unwrap_or_default() };
                ready_doc("vitals", &cpath, bytes, json!({
                    "generated": generated, "age_s": age.map_or(Value::Null, |a| json!(a as i64)),
                    "stale": age.map_or(Value::Null, |a| Value::Bool(a > stale_after_s as f64)), "stale_after_s": stale_after_s,
                    "unread_fab": unread_fab, "devices_error": doc["devices_error"], "boxes": boxes,
                    "links": dmap.get("links").cloned().unwrap_or_else(|| json!([])),
                    "cloud_drives": clouds,
                }))
            }
            Err(ReadError::NotFound) => missing_doc("vitals", &cpath, NO_DISKS_READ),
            Err(e) => unknown_doc("vitals", &cpath, &e),
        }
    })
}

fn mount_matches(pattern: &str, mount: &str) -> bool {
    if pattern.is_empty() { return false; }
    if pattern == mount { return true; }
    if let Some(tail) = pattern.strip_prefix("*/") { return mount.ends_with(&format!("/{tail}")); }
    false
}

/// Bounded per-host SMART wear, NVMe thermal throttling, ATA/media errors, and ECC summary from ~/.local/state/hw-vitals/<host>.json.
fn read_hw_vitals_host(home: &Path, host: &str) -> Option<Value> {
    if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) || host.contains("..") { return None; }
    let path = home.join(".local/state/hw-vitals").join(format!("{host}.json"));
    let (bytes, false) = fleetd_infra::fs::read_no_follow(&path, 262_144, false).ok()? else { return None };
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let mut wear: Vec<Value> = doc["wear"].as_object().into_iter().flatten().map(|(_, v)| json!({
        "dev": sv(v, "dev"), "model": sv(v, "model"), "used": v.get("used").cloned().unwrap_or(Value::Null),
        "days": v.get("days").cloned().unwrap_or(Value::Null), "gb_day": v.get("gb_day").cloned().unwrap_or(Value::Null), "text": sv(v, "text"),
    })).collect();
    wear.sort_by(|a, b| sv(a, "dev").cmp(sv(b, "dev")));
    let mut errors: Vec<String> = Vec::new();
    for key in ["ata", "media"] {
        for (k, v) in doc[key].as_object().into_iter().flatten() {
            if v.as_u64().is_some_and(|n| n > 0) { errors.push(format!("{k}={v}")); }
        }
    }
    Some(json!({
        "wear": wear,
        "nvme_slowed": doc.pointer("/nvme_slowed/summary").and_then(Value::as_str).unwrap_or(""),
        "nvme_warned": doc.pointer("/nvme_slowed/warned").and_then(Value::as_str).unwrap_or(""),
        "ecc": doc.pointer("/ecc/summary").and_then(Value::as_str).unwrap_or(""),
        "journal": doc.pointer("/journal/text").and_then(Value::as_str).unwrap_or(""),
        "errors": errors,
    }))
}

/// Read drive-map.toml (sibling of vitals.devices setting, or in node_history_dir), drive-map-check report, and cloud drives.
fn read_drive_extras(store: &BackingStore, pack_vitals: &Path) -> (Value, BTreeMap<(String, String), Value>, Vec<Value>) {
    let mut candidates = Vec::new();
    if let Ok(Some((sdoc, _))) = opt_doc(store, &store.global_path("settings.json")) {
        if let Some(dev) = sdoc.get("vitals.devices").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            if let Some(parent) = Path::new(dev.trim()).parent() { candidates.push(parent.join("drive-map.toml")); }
        }
    }
    candidates.push(crate::node_history::dir(store.settings()).join("drive-map.toml"));
    let dmap = candidates.into_iter().find_map(|p| {
        let (bytes, false) = fleetd_infra::fs::read_no_follow(&p, 524_288, false).ok()? else { return None };
        Some(parse_drive_map_toml(&String::from_utf8_lossy(&bytes)))
    }).unwrap_or_else(|| json!({"machines": {}, "links": []}));

    let mut cleaners = BTreeMap::new();
    if let Some(home) = store.user_home() {
        let rpath = home.join(".local/state/drive-map-check/report.json");
        if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(&rpath, 524_288, false) {
            if let Ok(rep) = serde_json::from_slice::<Value>(&bytes) {
                for r in rep["rows"].as_array().into_iter().flatten() {
                    let (host, cls) = (sv(r, "host"), sv(r, "class"));
                    if !host.is_empty() && !cls.is_empty() { cleaners.insert((host.to_owned(), cls.to_owned()), r.clone()); }
                }
            }
        }
    }
    let mut clouds = Vec::new();
    if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(pack_vitals, 2 * 1024 * 1024, false) {
        if let Ok(pv) = serde_json::from_slice::<Value>(&bytes) {
            clouds = pv["cloud_drives"].as_array().cloned().unwrap_or_default();
        }
    }
    if clouds.is_empty() {
        let gpath = crate::node_history::dir(store.settings()).join("cloud-gdrive_.json");
        if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(&gpath, 65_536, false) {
            if let Ok(g) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(ab) = g.get("about").and_then(Value::as_object) {
                    clouds.push(json!({"remote": "gdrive:", "read": sv(&g, "read"), "total": ab.get("total"), "used": ab.get("used"), "free": ab.get("free")}));
                }
            }
        }
    }
    (dmap, cleaners, clouds)
}

/// Compact line-oriented parser for the `[[machine]]`, `[[machine.drive]]`, `[[machine.drive.contents]]`, and `[[link]]`
/// tables of drive-map.toml (avoids modifying Cargo.lock).
fn parse_drive_map_toml(src: &str) -> Value {
    fn unquote(raw: &str) -> Value {
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix('"') {
            let (mut out, mut esc) = (String::new(), false);
            for ch in rest.chars() {
                if esc { out.push(ch); esc = false; }
                else if ch == '\\' { esc = true; }
                else if ch == '"' { return Value::String(out); }
                else { out.push(ch); }
            }
            return Value::String(out);
        }
        let body = s.split('#').next().unwrap_or("").trim();
        if let Ok(n) = body.parse::<i64>() { return json!(n); }
        if let Ok(f) = body.parse::<f64>() { return json!(f); }
        Value::String(body.to_owned())
    }
    let (mut machines, mut links) = (Map::new(), Vec::<Value>::new());
    let (mut cur_host, mut sec) = (String::new(), "");
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with('[') {
            sec = match line.split('#').next().unwrap_or("").trim() {
                "[[machine]]" => { cur_host.clear(); "machine" }
                "[[machine.drive]]" => {
                    if let Some(m) = machines.get_mut(&cur_host) { m["drives"].as_array_mut().map(|a| a.push(json!({"contents": []}))); }
                    "drive"
                }
                "[[machine.drive.contents]]" => {
                    if let Some(d) = machines.get_mut(&cur_host).and_then(|m| m["drives"].as_array_mut()).and_then(|a| a.last_mut()) {
                        d["contents"].as_array_mut().map(|a| a.push(json!({})));
                    }
                    "contents"
                }
                "[[link]]" => { links.push(json!({})); "link" }
                _ => "",
            };
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, val) = (k.trim(), unquote(v));
        match sec {
            "machine" if k == "host" => {
                cur_host = val.as_str().unwrap_or("").to_owned();
                if !cur_host.is_empty() { machines.entry(cur_host.clone()).or_insert_with(|| json!({"drives": []})); }
            }
            "machine" if matches!(k, "label" | "note" | "agents") => {
                if let Some(m) = machines.get_mut(&cur_host) { m[k] = val; }
            }
            "drive" if matches!(k, "mount" | "device" | "role" | "fence") => {
                if let Some(d) = machines.get_mut(&cur_host).and_then(|m| m["drives"].as_array_mut()).and_then(|a| a.last_mut()) { d[k] = val; }
            }
            "contents" if matches!(k, "class" | "gb" | "owner" | "copy" | "cleaner" | "goes_to") => {
                if let Some(c) = machines.get_mut(&cur_host).and_then(|m| m["drives"].as_array_mut()).and_then(|a| a.last_mut()).and_then(|d| d["contents"].as_array_mut()).and_then(|a| a.last_mut()) { c[k] = val; }
            }
            "link" if matches!(k, "a" | "b" | "speed" | "role" | "measured") => {
                if let Some(l) = links.last_mut() { l[if k == "role" { "link_role" } else { k }] = val; }
            }
            _ => {}
        }
    }
    json!({"machines": machines, "links": links})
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
            ready_doc("actuators", &path, bytes, json!({"toggles": toggle_rows(&settings, product.as_ref(), TOGGLES.iter().filter(|t| !crate::owner_reads::UNREAD_SWITCHES.contains(&t.name))), "sampling": {"rate_pct": rate, "key": RATE, "source": source}}))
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

pub(crate) fn mask_identity(email: &str) -> String {
    crate::owner_reads::masked_label(email, |local, domain| !local.is_empty() && !domain.is_empty())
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
        rows.push(json!({"label": lbl, "member_key": mkey, "left_pct": lpct, "size": fnum(d, "size"), "pool_pct": ppct, "reset_h": reset_h, "reset_at": d["reset_at"], "use_pct_per_h": fnum(d, "use_pct_per_h"), "why": Value::Null}));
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
    // Which window each number is of, when that window ends and when its account was read (http/picture.rs).
    for row in &mut rows {
        let of = details.get(sv(row, "label")).copied().flatten();
        let meter = of.and_then(|a| a["meters"].as_array()?.iter().find(|m| m["primary"] == true));
        let window = meter.and_then(|m| m["kind"].as_str()).map(str::to_owned).or_else(|| fnum(p, "window_h").map(|h| format!("{}d", h / 24.0)));
        let reading = json!({"window": window, "ends_at": meter.filter(|_| row["left_pct"].is_number()).and_then(|m| fnum(m, "reset_at")), "read_at": of.and_then(|a| fnum(a, "observed_at"))});
        row["reading"] = reading;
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

/// crate::plan_value's rows. A forecast that does not read gives none: the pools above already say why.
fn read_plan_value(store: &BackingStore, rows: &[Value], now: f64) -> Value {
    let forecast = opt_doc(store, &store.global_path(".state/even-pace.json")).ok().flatten().map_or(Value::Null, |(doc, _)| doc); // fail-open-allow: said by the pools
    crate::plan_value::value(&forecast, rows, &fleetd_infra::statusline_readings(&store.global_dir()), now)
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
            out.insert("plan_value".into(), read_plan_value(store, &rows, now));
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
/// config_home/projects walk session_transcript does. Feeds the /sessions Size cell (the walk receipt
/// found "?" on every row because seats/*.json and harness-sessions/*.json carry no size fields).
fn transcript_size(store: &BackingStore, rec: &Value, session: &str) -> Option<u64> {
    // A packed file's size on disk is not the session's.
    let path = session_transcript(store, rec, session).filter(|p| !fleetd_infra::transcript::is_packed(p))?;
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
            const SYNTHETIC_TITLE_PREFIXES: &[&str] = &[
                "You are summarizing a Claude Code session",
                "You are a daily memory",
            ];
            for row in rows {
                if SYNTHETIC_TITLE_PREFIXES.iter().any(|p| sv(row, "title").starts_with(*p)) {
                    row["synthetic"] = Value::Bool(true);
                }
            }
        }
    }
    data
}

use crate::veto::is_hex40;

fn expert_commit_drift(v: &Value) -> Option<u64> {
    if let Some(n) = v.get("drift").and_then(Value::as_u64) {
        return Some(n);
    }
    let repo_raw = sv(v, "repo").trim();
    let base = sv(v, "built_at_commit").trim().to_ascii_lowercase();
    let (repo_raw, base) = if !repo_raw.is_empty() && is_hex40(&base) {
        (repo_raw, base)
    } else {
        let tip = sv(v, "drift_tip").trim().to_ascii_lowercase();
        if !is_hex40(&tip) { return None; }
        (sv(v, "drift_repo").trim(), tip)
    };
    let repo = Path::new(repo_raw);
    if !repo.is_absolute() || !repo.is_dir() {
        return None;
    }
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
        // Neither the folder nor the registry: no expert was ever opened, which is an answer and not a failed read.
        Err(ReadError::NotFound) => ready_fact("experts", &path, 0, "records", Value::Array(Vec::new())),
        Err(e) => unknown_fact("experts", dir, &e, "records"),
    }
}

/// How many cures of red landings the page reads: some two days of them.
const FIRE_CURES_READ: usize = 60;

/// The newest cures of red landings (`land-*`, resident.rs `land_reds`): when each began, its lane, and how it ended.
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
        let traj_dir = store.global_path("fire/traj");
        let Ok(entries) = fs::read_dir(&traj_dir) else { return unknown_doc("fire record", p, &ReadError::NotFound) };
        let dirs = entries.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("land-")).map(|e| (mtime_s(&e.path()), e.path())).collect();
        let (cures, bytes) = fire_cures(store, dirs);
        ready_doc("fire record", &traj_dir, bytes, json!({"cures": cures}))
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
    let default_global = store.global_path("artifacts/fleet/runtime/FEATURES.md");
    let primary = store.root().join("release/FEATURES.md");
    let root_features = store.root().join("FEATURES.md");
    // The release tree under the global dir, not a retired front checkout. `newest_release_file` is the discovery.
    for cand in [primary, root_features, default_global] {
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
        for pat in &store.settings().skill_homes {
            if let Some(spelled) = config_expand_pattern(pat, fleet_home.as_deref(), user_home.as_deref()) {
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

fn session_transcript(store: &BackingStore, rec: &Value, session: &str) -> Option<PathBuf> {
    if let Some(home) = rec.get("config_home").and_then(Value::as_str).map(str::trim).map(Path::new).filter(|p| p.is_absolute()) {
        if let Ok(Some(path)) = crate::sensors::find_transcript(home, session, Some(store.limits().max_directory_records)) { return Some(path); }
    }
    let home = store.user_cache_fleet().and_then(|c| c.parent()?.parent().map(Path::to_path_buf))?;
    let agy = home.join(".gemini/antigravity-cli/brain").join(session).join(".system_generated/logs/transcript.jsonl");
    fs::symlink_metadata(&agy).is_ok_and(|m| m.file_type().is_file()).then_some(agy)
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
                let roles = json!(["serving", "trial", "comparison", "longtail", "off", "dropped"]);
                let assigns = parse_json_setting(setting("models.assign")).unwrap_or_else(|| json!({}));
                let props = parse_json_setting(setting("models.proposals")).unwrap_or_else(|| json!([]));
                let tree = parse_json_setting(setting("models.review_tree")).unwrap_or_else(|| json!(["council", "wait-for-reset"]));
                let scores_rows = resolve_models_scores_path(store, "_global/model-scores.jsonl")
                    .and_then(|p| opt_jsonl(store, &p).ok().flatten());
                let camps: Vec<Value> = scores_rows.into_iter().flat_map(|(rows, _)| rows.into_iter().rev().take(20)).map(|r| {
                    let score = match r.get("score") { Some(Value::Number(n)) => Value::Number(n.clone()), Some(Value::String(s)) if !s.trim().is_empty() => Value::String(s.trim().to_owned()), _ => Value::Null };
                    let status = if !sv(&r, "status").is_empty() { sv(&r, "status") } else if score.is_null() { "unscored" } else { "scored" };
                    json!({"name": sv(&r, "axis"), "model": sv(&r, "subject"), "score": score, "status": status})
                }).collect();
                let (local_serving, local_speed) = read_local_models(store);
                ready_doc("models", &path, bytes, json!({
                    "roles": roles, "assignments": assigns, "proposals": props, "review_tree": tree,
                    "evals": {"campaigns": camps}, "local_serving": local_serving, "local_speed": local_speed,
                }))
            }
            Err(e) => unknown_doc("models", &path, &e),
        }
    })
}

/// Active local GPU cards / inference serving workloads (from pack-vitals/vitals.json) and local-speed.json.
fn read_local_models(store: &BackingStore) -> (Value, Value) {
    let dir = crate::node_history::dir(store.settings());
    let mut serving = Value::Null;
    for path in [dir.join("vitals.json"), store.user_cache_fleet().map_or_else(PathBuf::new, |d| d.join("vitals.json"))] {
        if path.as_os_str().is_empty() { continue; }
        if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(&path, 2 * 1024 * 1024, false) {
            if let Ok(doc) = serde_json::from_slice::<Value>(&bytes) {
                let mut hosts = Vec::new();
                for n in doc["nodes"].as_array().into_iter().flatten() {
                    let cards = n["gpu_cards"].as_array().cloned().unwrap_or_default();
                    let wls: Vec<Value> = n["workloads"].as_array().into_iter().flatten().filter(|w| {
                        let (k, nm) = (sv(w, "kind"), sv(w, "name"));
                        k == "inference-service" || ["serve", "llama", "vllm", "sglang", "ollama"].iter().any(|p| nm.contains(p))
                    }).cloned().collect();
                    if !cards.is_empty() || !wls.is_empty() {
                        hosts.push(json!({"host": sv(n, "host"), "gpu_cards": cards, "workloads": wls}));
                    }
                }
                serving = json!({"generated": sv(&doc, "generated"), "hosts": hosts});
                break;
            }
        }
    }
    let mut speed = Value::Null;
    if let Ok((bytes, false)) = fleetd_infra::fs::read_no_follow(&dir.join("local-speed.json"), 262_144, false) {
        if let Ok(doc) = serde_json::from_slice::<Value>(&bytes) {
            let rows: Vec<Value> = doc.as_object().into_iter().flatten().filter_map(|(name, v)| {
                let la = v.get("last_active")?;
                Some(json!({"model": name, "prefill": la.get("prefill"), "decode": la.get("decode"), "at": la.get("at")}))
            }).collect();
            speed = Value::Array(rows);
        }
    }
    (serving, speed)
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
        // The url alone: the shipped row holds no commands, so it is not a whole project.
        let url = rows.iter().filter_map(|r| r.split_once('=')).find(|(name, _)| name.trim() == project.name)
            .and_then(|(_, row)| serde_json::from_str::<Value>(row.trim()).ok())
            .and_then(|row| row["url"].as_str().map(fleetd_infra::routeread::normalize_remote));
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
    let _ = store;
    let zone = fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap_or_else(|_| fleetd_infra::time::Zone::utc());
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

/// What one trunk-lands dir keeps: the stamp it was read under, the lands, and the ledger's byte count.
struct TrunkLandsHeld {
    key: TrunkLandsCacheKey,
    entries: Arc<Vec<LandEntry>>,
    /// The ledger's own byte count, reported with the read.
    bytes: u64,
}

/// The entry's share of the memory's byte count, as the hand-rolled cache reckoned it.
fn trunk_lands_held_bytes(dir: &Path, entries: &[LandEntry]) -> usize {
    dir.as_os_str()
        .len()
        .saturating_add(entries.len().saturating_mul(std::mem::size_of::<LandEntry>()))
        .saturating_add(
            entries
                .iter()
                .map(|e| e.sha.capacity() + e.repo.capacity() + e.root.capacity() + e.lane.capacity())
                .sum::<usize>(),
        )
        .saturating_add(256)
}

static TRUNK_LANDS_CACHE: OnceLock<Mutex<ByteCache<PathBuf, TrunkLandsHeld>>> = OnceLock::new();

fn trunk_lands_cache() -> &'static Mutex<ByteCache<PathBuf, TrunkLandsHeld>> {
    TRUNK_LANDS_CACHE.get_or_init(|| {
        // The byte count was always tracked and never bounded; the count is the whole bound.
        Mutex::new(ByteCache::new(TRUNK_LANDS_CACHE_MAX, usize::MAX))
    })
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
        // A held dir under another stamp is not used: the read below is a miss, not a touch.
        if c.peek(dir).is_some_and(|e| e.key == *key) {
            if let Some(e) = c.get(dir) {
                return Ok((!e.entries.is_empty()).then_some((Arc::clone(&e.entries), e.bytes)));
            }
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
            let approx = trunk_lands_held_bytes(dir, entries.as_slice());
            c.insert(dir.to_path_buf(), TrunkLandsHeld { key, entries, bytes }, approx);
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

/// Where a land's commit is held: the checkout its record names, else, where it names none (a landing the landing system
/// made), that system's own clone of the project, which is also what pushed it.
fn land_checkout(store: &BackingStore, e: &LandEntry) -> String {
    if !e.root.is_empty() || e.land_project.is_empty() { return e.root.clone(); }
    store.global_path(&format!("land/{}", e.land_project)).display().to_string()
}

fn read_landed(store: &BackingStore, primary: PathBuf) -> PageData {
    use fleetd_infra::time::UtcTimestamp;
    let LandRead { mut entries, sources, stopped, .. } = match land_entries(store, Some(&primary)) {
        Ok(read) => read,
        Err(report) => return PageData::unknown(report),
    };
    entries.sort_by(|a, b| (a.at, &a.sha, &a.repo).cmp(&(b.at, &b.sha, &b.repo)));
    let cap = store.limits().lands_shown.min(store.limits().max_log_rows);
    entries.drain(..entries.len().saturating_sub(cap));
    // Each land's own words, one git read per checkout; a legacy row already carries them.
    let mut by_common: BTreeMap<PathBuf, Vec<&str>> = BTreeMap::new();
    for e in entries.iter().filter(|e| e.legacy.is_none()) {
        if let Some(common) = resolve_landed_common_dir(&land_checkout(store, e)) { by_common.entry(common).or_default().push(e.sha.as_str()); }
    }
    let subjects: BTreeMap<String, String> = by_common.iter().flat_map(|(common, shas)| commit_subjects(common, shas)).collect();
    drop(by_common);
    let rows: Vec<Value> = entries.into_iter().map(|e| {
        if let Some(row) = e.legacy { return row; }
        let ts = e.at.and_then(|at| UtcTimestamp::from_unix_parts(at, 0)).map(UtcTimestamp::format_utc_seconds);
        let lane = if e.undone { format!("{} (undone)", e.lane) } else { e.lane };
        json!({"ts": ts, "subject": subjects.get(&e.sha), "sha": e.sha, "project": e.repo, "repo": e.repo, "land_project": e.land_project, "lane": lane, "author": e.author, "undone": e.undone})
    }).collect();
    let mut facts = Map::from_iter([("rows".into(), Value::Array(rows))]);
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

/// What one summary keeps: the stamps it was folded under, when the ledgers last stood as folded,
/// and the fold's own parts for the caller's `fold`.
struct LandSummaryHeld {
    stamps: LandSummaryStamps,
    /// When the ledgers last stood as this entry was folded from.
    current: std::time::Instant,
    repos: usize,
    dated: Vec<(i64, String)>,
    stopped: Option<String>,
}

/// The entry's share of the memory's byte count, as the hand-rolled cache reckoned it.
fn land_summary_held_bytes(key: &Path, dated: &Vec<(i64, String)>) -> usize {
    key.as_os_str()
        .len()
        .saturating_add(dated.capacity().saturating_mul(std::mem::size_of::<(i64, String)>()))
        .saturating_add(dated.iter().map(|(_, r)| r.capacity()).sum::<usize>())
        .saturating_add(256)
}

static LAND_SUMMARY_CACHE: OnceLock<Mutex<ByteCache<PathBuf, LandSummaryHeld>>> = OnceLock::new();

fn land_summary_cache() -> &'static Mutex<ByteCache<PathBuf, LandSummaryHeld>> {
    LAND_SUMMARY_CACHE.get_or_init(|| {
        // The byte count was always tracked and never bounded; the count is the whole bound.
        Mutex::new(ByteCache::new(LAND_SUMMARY_CACHE_MAX, usize::MAX))
    })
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
        // The stamp check is a peek: an entry that does not serve is not a use, as before.
        let serve = c.peek(&global).and_then(|e| {
            let same = before.as_ref() == Some(&e.stamps);
            let age = e.current.elapsed();
            (same || (crate::engine_lands::waited() && age <= LAND_SUMMARY_HELD)).then_some((same, age))
        });
        if let Some((same, age)) = serve {
            if !same {
                fold_land_summary_behind(store);
                crate::engine_lands::given_from(age);
            }
            let mut out = None;
            c.update_in_place(&global, |e| {
                if same {
                    e.current = std::time::Instant::now();
                }
                out = Some(fold(e.repos, &e.dated, &e.stopped));
                land_summary_held_bytes(&global, &e.dated)
            });
            return Ok(out.expect("the entry was just read"));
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
            let approx = land_summary_held_bytes(&global, &dated);
            c.insert(
                global,
                LandSummaryHeld { stamps, current: std::time::Instant::now(), repos, dated, stopped },
                approx,
            );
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

/// The newest change that landed in one project and was not taken out again: when, and what it is called. It is the one
/// of `repo`, else of the project's own name, as [`newest_land_by_repo`] is asked. None: none landed, or the ledgers did not read.
pub(crate) fn last_land(store: &BackingStore, project: &str, repo: &str) -> Option<(i64, String)> {
    let now = now_unix_f64() as i64;
    let read = land_entries(store, Some(&store.global_path("lands.jsonl"))).ok()?;
    let newest = |repo: &str| read.entries.iter()
        .filter(|e| !repo.is_empty() && e.repo == repo && !e.undone && e.at.is_some_and(|at| (0..=now).contains(&at)))
        .max_by_key(|e| e.at);
    let land = newest(repo).or_else(|| newest(project))?;
    let own = land.legacy.as_ref().map(|row| sv2(row, "subject", "title").to_owned()).filter(|s| !s.is_empty());
    let subject = own.or_else(|| commit_subjects(&resolve_landed_common_dir(&land_checkout(store, land))?, &[&land.sha]).pop().map(|(_, s)| s));
    Some((land.at?, subject.map_or_else(|| land.lane.clone(), |s| crate::veto::plain_subject(&s))))
}

/// What the change of each commit is called, in the Landed table's own words, without the `fix(x):` head and the task
/// number. None: that commit is not here to read.
pub(crate) fn titles(repo: &Path, shas: &[&str]) -> Vec<Option<String>> {
    let said: BTreeMap<String, String> = repo.to_str().and_then(resolve_landed_common_dir).map(|common| commit_subjects(&common, shas)).into_iter().flatten().collect();
    shas.iter().map(|sha| said.get(*sha).map(|s| crate::veto::plain_subject(s))).collect()
}

use crate::veto::{subject_cache, Subject::Resolved};

/// Each commit's own subject line, in one git read of those not yet kept; a land or a bare merge ("land lane/x", "Merge remote-tracking branch
/// ..."), which names no change, is said by the newest change of the side it brought in. A commit this checkout does not
/// hold is left out, and so is every one when git does not answer: the caller then names the land by its lane.
fn commit_subjects(common: &Path, shas: &[&str]) -> Vec<(String, String)> {
    let shas: Vec<&str> = shas.iter().copied().filter(|sha| fleetd_infra::notary_receipt::is_sha(sha)).collect();
    let mut held: BTreeMap<&str, String> = BTreeMap::new();
    {
        let mut cache = subject_cache();
        held.extend(shas.iter().filter_map(|&sha| Some((sha, cache.get(Resolved, common, sha)??))));
    }
    held.extend(read_subjects(common, &shas.iter().copied().filter(|sha| !held.contains_key(sha)).collect::<Vec<_>>()));
    shas.iter().filter_map(|&sha| Some((sha.to_owned(), held.get(sha)?.clone()))).collect()
}

/// The git read of [`commit_subjects`], which keeps what it could say whole.
fn read_subjects<'a>(common: &Path, shas: &[&'a str]) -> Vec<(&'a str, String)> {
    // With no commit named, git would answer for HEAD.
    if shas.is_empty() { return Vec::new(); }
    let mut git = std::process::Command::new("git");
    git.args(fleetd_infra::child::QUIET_GIT).arg("--git-dir").arg(common)
        .args(["log", "--no-show-signature", "--format=%H%x09%P%x09%s", "--date-order", "--ignore-missing", "-n", "3000"]).args(shas)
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
        // Not kept when the walk ran past what git listed: a later read may see further.
        let mut whole = true;
        if names_none(said) {
            // Down the brought side's own line, past its merges of main, to its newest change.
            let mut at = parents.get(1);
            whole = false;
            while let Some((up, its)) = at.and_then(|c| read.get(c)) {
                if up.len() < 2 { said = its; whole = true; break; }
                at = up.first();
            }
            whole |= parents.len() < 2;
        }
        if whole { subject_cache().insert(Resolved, common, sha, Some(said.to_owned())); }
        Some((sha, said.to_owned()))
    }).collect()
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
mod land_ledger_tests {
    use super::*;
    use crate::backing::ReadLimits;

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
}

#[cfg(test)]
mod card_trial_tests {
    use super::*;

    #[test]
    fn a_card_s_trial_time_is_the_whole_of_its_holds() {
        let (midnight, now, h) = (1_000_000, 1_000_000 + 10 * 3600, 3600);
        let row = |at: i64, ended: i64, purpose: &str| json!({"node": "a", "ended_at": ended, "book": {"at": at, "purpose": purpose}});
        let reply = json!({
            "ended": [
                row(midnight - 2 * h, midnight + h, "cards=c1,c2 one"),
                row(midnight, midnight + h, "cards=c1 at the same time"),
                row(midnight, now, "cards=c1 coding: serving"),
                row(midnight, now, "cards=c1 the landing system's load test"),
                row(midnight, now, "cards=none two"),
                row(midnight - h, midnight, "cards=rtxc1 the same card by its long name, jobs on Genies own server"),
            ],
            "holds": [{"host": "a", "book": {"at": now - 2 * h, "purpose": "cards=c1 running"}}],
            "planned": [{"host": "a", "book": {"at": now + 2 * h, "purpose": "cards=c3 later"}}, {"host": "a", "book": {"at": now + h, "purpose": "cards=rtxc3 sooner, by the long name"}}],
        });
        let got = card_trials(&reply, now, midnight);
        let of = |card: &str| &got[&("a".to_owned(), card.to_owned())];
        assert_eq!(of("c1"), &CardTrial { today_s: 3 * h, week_s: 5 * h, next: None }); // rtxc1's hour lies inside the first hold
        assert_eq!(of("c2"), &CardTrial { today_s: h, week_s: 3 * h, next: None });
        assert_eq!(of("c3"), &CardTrial { today_s: 0, week_s: 0, next: Some(now + h) });
        assert_eq!(got.len(), 3);
    }
}

#[cfg(test)]
mod held_census_tests {
    use super::*;
    use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}, mpsc};
    use std::time::Duration;

    fn fleet_argv() -> Vec<String> {
        vec!["fleet".into(), "friction".into(), "--days".into(), "7".into(), "--json".into()]
    }

    fn reply_op(state: Arc<Mutex<Result<String, String>>>, calls: Arc<AtomicUsize>) -> crate::live::LocalOp {
        Arc::new(move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            let line = state.lock().unwrap().clone()?;
            Ok(json!({"lines": [line]}))
        })
    }

    #[test]
    fn held_census_retries_failed_and_unreadable_without_waiting_for_fresh_s() {
        let argv = fleet_argv();

        // Failed (Err) census must not stay pinned for fresh_s (15 s).
        let kept = crate::cache::Kept::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = Arc::new(Mutex::new(Err("transient refusal".to_owned())));
        let op = reply_op(Arc::clone(&answer), Arc::clone(&calls));

        assert!(held_census(&kept, 15.0, &argv, 2.0, Some(&op)).is_err());

        *answer.lock().unwrap() = Ok(json!({"checks": {"argv-guard": {"hub-cost": 7}}, "total": 7}).to_string());
        let recovered = held_census(&kept, 15.0, &argv, 2.0, Some(&op)).expect("must retry past failed census");
        assert_eq!(recovered.0["total"], 7);

        // A fresh good census IS reused within fresh_s without calling op again.
        let before = calls.load(Ordering::SeqCst);
        let reused = held_census(&kept, 15.0, &argv, 2.0, Some(&op)).expect("fresh good census reused");
        assert_eq!(reused.0["total"], 7);
        assert_eq!(calls.load(Ordering::SeqCst), before);

        // An "unreadable" census document must not stay pinned for fresh_s either.
        let kept_unreadable = crate::cache::Kept::default();
        let calls2 = Arc::new(AtomicUsize::new(0));
        let answer2 = Arc::new(Mutex::new(Ok(json!({"unreadable": "ledger corrupt"}).to_string())));
        let op2 = reply_op(Arc::clone(&answer2), Arc::clone(&calls2));

        let first = held_census(&kept_unreadable, 15.0, &argv, 2.0, Some(&op2)).expect("unreadable doc returned");
        assert!(first.0.get("unreadable").is_some());

        *answer2.lock().unwrap() = Ok(json!({"checks": {"argv-guard": {"hub-cost": 9}}, "total": 9}).to_string());
        let recovered2 = held_census(&kept_unreadable, 15.0, &argv, 2.0, Some(&op2)).expect("must retry past unreadable census");
        assert!(recovered2.0.get("unreadable").is_none(), "got stale unreadable: {:?}", recovered2.0);
        assert_eq!(recovered2.0["total"], 9);
    }

    #[test]
    fn held_census_does_not_return_expired_census_on_timeout() {
        let argv = fleet_argv();
        for fresh_s in [15.0, (CENSUS_OLD_S as f64) * 2.0] {
            let kept = crate::cache::Kept::default();
            kept.put_aged(
                Ok((json!({"checks": {"argv-guard": {"hub-cost": 42}}, "total": 42}), 40)),
                Duration::from_secs(CENSUS_OLD_S + 1),
            );
            let (tx, rx) = mpsc::channel::<()>();
            let rx = Arc::new(Mutex::new(rx));
            let blocking_op: crate::live::LocalOp = Arc::new(move |_, _| {
                let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                Ok(json!({"lines": [json!({"checks": {}, "total": 99}).to_string()]}))
            });

            let result = held_census(&kept, fresh_s, &argv, 0.05, Some(&blocking_op));
            let _ = tx.send(());
            assert!(
                result.is_err(),
                "fresh_s={fresh_s}: timed-out refresh must not return expired (>= CENSUS_OLD_S) census, got {result:?}"
            );
        }

        // Stale-but-not-old (< CENSUS_OLD_S) good census still returns immediately without blocking on a slow refresh.
        let kept_swr = crate::cache::Kept::default();
        kept_swr.put_aged(
            Ok((json!({"checks": {}, "total": 12}), 20)),
            Duration::from_secs(30),
        );
        let (tx, rx) = mpsc::channel::<()>();
        let rx = Arc::new(Mutex::new(rx));
        let slow_op: crate::live::LocalOp = Arc::new(move |_, _| {
            let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
            Ok(json!({"lines": [json!({"checks": {}, "total": 13}).to_string()]}))
        });
        let swr = held_census(&kept_swr, 15.0, &argv, 2.0, Some(&slow_op)).expect("stale-but-not-old census served immediately");
        let _ = tx.send(());
        assert_eq!(swr.0["total"], 12);
    }
}
