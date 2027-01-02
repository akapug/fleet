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
use crate::pages_b2::sv;
use fleetd_bones::settings::NO_FAB;
use fleetd_infra::filecache::AppendProbe;
use fleetd_infra::time::now_epoch as now_unix_f64;
use fleetd_store::settings::{val, SettingsDuty};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// The landing ledger, the quota and the machines: one reader family each, in its own file.
pub(crate) mod lands;
pub(crate) mod machines;
pub(crate) mod quota;
pub(crate) use lands::{land_summary, last_land, newest_land_by_repo, read_land_runs, read_landed, titles, EstateSettings, LandRun};
pub(crate) use machines::{card_bookings, card_trials, read_capacity, read_drives, read_nodes, CardBookings, CardTrial, NO_DISKS_READ};
pub(crate) use quota::{mask_identity, read_quota, read_quota_precompute, NO_ACCOUNTS_YET};

/// The shipped fleet catalog (fleetd-store's shipped_fleet.json), parsed once: a key's default where the estate's
/// settings.json does not set it. As in fleetd-seats::duty::settings, read without a store dependency.
fn shipped_fleet_raw() -> &'static str {
    fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))
}

static SHIPPED_FLEET: std::sync::LazyLock<&'static Value> = std::sync::LazyLock::new(|| {
    fleetd_infra::json::compiled_in(shipped_fleet_raw())
});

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
    guards_settings(&mut doc, store, decisions);
    ready_doc("fleet friction", &call, bytes, doc)
}

/// The Guards page without its week of refusals: read from settings and files alone, no call.
pub(crate) fn read_guards_settings(store: &BackingStore, decisions: Option<&crate::decisions::DecisionStore>) -> PageData {
    let mut doc = json!({});
    guards_settings(&mut doc, store, decisions);
    ready_doc("settings", Path::new("settings.json"), 0, doc)
}

fn guards_settings(doc: &mut Value, store: &BackingStore, decisions: Option<&crate::decisions::DecisionStore>) {
    let map = |name: &str| opt_doc(store, &store.global_path(name)).ok().flatten().and_then(|(d, _)| d.as_object().cloned()).unwrap_or_default();
    // A value whose time ran out stays in the file: what stood before it holds.
    let mut settings = fleetd_infra::settings_until::until_view(&map("settings.json"), fleetd_infra::time::now_epoch());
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
    let own_home = decisions.map(|d| d.own_home.clone()).unwrap_or_default();
    doc["members"] = Value::Array(crate::guards_page::read_members(decisions.map_or(&store.global_dir(), |d| d.state_root()), &store.global_dir(), &own_home, value(crate::guards_page::JOIN_KEY).as_ref(), value(crate::guards_page::MEMBERS_KEY).as_ref()));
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
    doc["typed_there"] = Value::Array(crate::guards_page::read_typed_there(&store.global_dir(), &own_home, value(crate::guards_page::JOIN_KEY).as_ref(), value(fleetd_line::OWNER_WRITES_THERE).as_ref()));
    doc["sign_in"] = Value::Array(crate::linked::rows(&store.global_dir(), value(crate::guards_page::JOIN_KEY).as_ref(), value(crate::linked::KEY).as_ref()));
    let end = |key| product.as_ref().and_then(|p| crate::guards_page::key_end(p, key));
    doc["ends"] = json!({"modes": end(fleetd_infra::guardmodes::KEY), "turn": end(crate::guards_page::TURN_KEY), "guest": end(crate::guards_page::GUEST_KEY), "machines": end(crate::guards_page::HOSTS_KEY), "grant_scope": end(crate::guards_page::GRANT_SCOPE_KEY), "members": end(crate::guards_page::MEMBERS_KEY), "answers": end(fleetd_chat::owner_cards::PEOPLE_ANSWER), "looks": end(fleetd_line::LOOK_KEY), "own_talk": end(fleetd_line::OWN_TALK_KEY), "typed_there": end(fleetd_line::OWNER_WRITES_THERE), "sign_in": end(crate::linked::KEY), "visitors": end(crate::people::KEY), "paths": end(crate::guards_page::PATHS_KEY), "trust": end(fleetd_seats::cliprompt::KEY)});
    doc["back"] = crate::guards_back::read(product.as_ref());
    doc["trust"] = crate::guards_page::read_trust(product.as_ref());
    doc["machines"] = Value::Array(crate::guards_page::read_machines(&store.global_dir(), settings.get(crate::guards_page::HOSTS_KEY)));
    doc["outward"] = decisions.map_or_else(|| Value::from("this door has no card record"), |d| crate::outward::read(d).map_or_else(Value::from, Value::from));
    doc["store_edits"] = Value::Array(crate::guards_page::read_store_edits(&store.global_dir()));
    doc["modes"] = settings.get(fleetd_infra::guardmodes::KEY).cloned().unwrap_or_else(|| json!({}));
    doc["elsewhere"] = json!(elsewhere);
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
