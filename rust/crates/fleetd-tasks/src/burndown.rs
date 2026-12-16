//! The ledger's daily burn-down (gen3 fleetd/burndown.py, the measure, and fleetd/burndowntick.py, its writer and clock, at
//! a8e73dcfbc): one day row per local day, from each covered project's own task ledger, read only.
//!
//! PLAN.md's Done-means: "The ledger burns down, measured over a week" (owner 10-30). A pass reads each project in
//! `burndown.projects` from its ledger (the path ledger-routes.json routes it to, else `<fab home>/<project>/tasks.jsonl`)
//! in the canonical line grammar (gen3 taskstate.py `_row_verdict`). Each row is one problem; its history becomes burn-down
//! events: the first sighting is `opened` at the row's filing time, a move out of open or in_progress is `closed`, a
//! move back is `reopened`. The day row carries, per project and in total: open now, opened and closed in the window, net.
//!
//! Laws (gen3's): one row per local day (a second pass the same day writes nothing, rc 0); a project whose ledger cannot be
//! read refuses the whole pass (rc 3, nothing written); `open` is the latest-status count and the fold's own count rides
//! beside it as `fold_open`, a disagreement named on the row.
//!
//! Not ported: gen3 `measure`'s `series` (the per-day open counts) and `render`, which no gen5 reader takes; the row's
//! `tz` is the zone's offset (`UTC`, `UTC-08:00`) where gen3 wrote the zone's abbreviation (`%Z`), because
//! fleetd_infra::time::Zone does not carry abbreviations.

use fleetd_infra::fs::chain;
use fleetd_infra::time::Zone;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SCHEMA: &str = "fleet-burndown-day/1";
pub const DAY_S: f64 = 86400.0;
const OPEN: [&str; 2] = ["open", "in_progress"];
const FIGURES: [&str; 4] = ["open", "opened", "closed", "net"];
const KINDS: [&str; 4] = ["opened", "closed", "reopened", "note"];
/// gen3 taskstate.MAX_EVENT_BYTES: a line this long or longer is no row.
const MAX_EVENT_BYTES: usize = 64 * 1024;
/// gen3 ledgerfile.DEFAULT_LOCK_WAIT_S.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// One burn-down event (gen3 burndown SCHEMA fields).
#[derive(Clone, Debug)]
pub struct Event {
    pub problem: String,
    pub kind: &'static str,
    pub ts: Value,
    pub id: String,
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|_| !v.is_boolean())
}

/// gen3 burndown `measure` without the series: (open, problems, opened, closed, unknown, orphan_closes) over the events,
/// opened and closed counted over (`since`, `now`].
pub fn measure(events: &[Event], now: f64, since: f64) -> Map<String, Value> {
    // (ts, input order): the same events in any input order fold to the same rows.
    let mut ordered: Vec<(f64, usize, &Event)> = events.iter().enumerate().map(|(i, e)| (num(&e.ts).unwrap_or(0.0), i, e)).collect();
    ordered.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then(a.1.cmp(&b.1)));
    let (mut seen, mut unknown, mut orphan) = (HashSet::new(), 0u64, 0u64);
    let mut state: HashMap<&str, bool> = HashMap::new();
    let (mut opened, mut closed) = (0u64, 0u64);
    for (_, _, e) in &ordered {
        if !seen.insert(e.id.as_str()) {
            unknown += 1;
            continue;
        }
        if e.problem.trim().is_empty() || !KINDS.contains(&e.kind) {
            unknown += 1;
            continue;
        }
        let open = state.entry(e.problem.trim()).or_insert(false);
        match e.kind {
            "opened" | "reopened" => *open = true,
            "closed" => {
                if !*open {
                    orphan += 1;
                }
                *open = false;
            }
            _ => {}
        }
        if let Some(ts) = num(&e.ts) {
            if since < ts && ts <= now {
                match e.kind {
                    "opened" | "reopened" => opened += 1,
                    "closed" => closed += 1,
                    _ => {}
                }
            }
        }
    }
    let mut m = Map::new();
    m.insert("open".into(), json!(state.values().filter(|o| **o).count()));
    m.insert("problems".into(), json!(state.len()));
    m.insert("opened".into(), json!(opened));
    m.insert("closed".into(), json!(closed));
    m.insert("unknown".into(), json!(unknown));
    m.insert("orphan_closes".into(), json!(orphan));
    m
}

/// gen3 taskstate `_row_verdict`: an object with a truthy id, or None.
fn row_of(raw: &[u8]) -> Option<Map<String, Value>> {
    if raw.len() >= MAX_EVENT_BYTES {
        return None;
    }
    let row: Map<String, Value> = serde_json::from_slice(raw).ok()?;
    let truthy = match row.get("id")? {
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::Bool(b) => *b,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Null => false,
    };
    truthy.then_some(row)
}

fn truthy(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    })
}

/// One ledger read: its events, the latest status by id, and its bytes.
pub type LedgerRead = (Vec<Event>, BTreeMap<String, Value>, u64);

/// Read one newline-terminated line while capping buffered bytes at `MAX_EVENT_BYTES + 1` so an oversized line never OOMs.
fn read_bounded_line<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> std::io::Result<usize> {
    out.clear();
    let mut total = 0usize;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            let room = MAX_EVENT_BYTES.saturating_sub(out.len());
            let copy = take.min(room);
            out.extend_from_slice(&buf[..copy]);
            if copy < take {
                out.push(b'\n');
            }
            reader.consume(take);
            return Ok(total.saturating_add(take));
        }
        let len = buf.len();
        let room = MAX_EVENT_BYTES.saturating_sub(out.len());
        if room > 0 {
            out.extend_from_slice(&buf[..len.min(room)]);
        }
        reader.consume(len);
        total = total.saturating_add(len);
    }
}

/// gen3 burndowntick `events_of`: (events, latest status by id, bytes) from one ledger, read only, in file order.
pub fn events_of(path: &Path) -> Result<LedgerRead, String> {
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| format!("{}: {}", path.display(), e))?;
    let meta = file.metadata().map_err(|e| format!("{}: {}", path.display(), e))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let size = meta.len();
    let (mut status, mut events): (BTreeMap<String, Value>, Vec<Event>) = (BTreeMap::new(), Vec::new());
    let mut reader = BufReader::new(file);
    let mut raw = Vec::new();
    let mut n = 0usize;
    loop {
        let got = read_bounded_line(&mut reader, &mut raw).map_err(|e| format!("{}: {}", path.display(), e))?;
        if got == 0 || raw.last() != Some(&b'\n') {
            break; // a torn tail: a writer mid-append; the next pass reads it whole
        }
        let line = n;
        n += 1;
        let Some(row) = row_of(&raw[..raw.len() - 1]) else { continue };
        let rid = match &row["id"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let st = row.get("status").cloned().unwrap_or(Value::Null);
        let now_open = st.as_str().is_some_and(|s| OPEN.contains(&s));
        let ts = truthy(row.get("last_updated")).or(row.get("ts")).cloned().unwrap_or(Value::Null);
        match status.get(&rid) {
            None => {
                let filed = truthy(row.get("ts")).cloned().unwrap_or_else(|| ts.clone());
                events.push(Event { problem: rid.clone(), kind: "opened", ts: filed, id: format!("{rid}#{line}") });
                if !now_open {
                    events.push(Event { problem: rid.clone(), kind: "closed", ts: ts.clone(), id: format!("{rid}#{line}c") });
                }
            }
            Some(before) => {
                let was_open = before.as_str().is_some_and(|s| OPEN.contains(&s));
                if was_open != now_open {
                    let kind = if now_open { "reopened" } else { "closed" };
                    events.push(Event { problem: rid.clone(), kind, ts: ts.clone(), id: format!("{rid}#{line}") });
                }
            }
        }
        status.insert(rid, st);
    }
    Ok((events, status, size))
}

/// The ledger's rows by id, later lines winning (gen3 staleverb.read_ledgers' fold): the same complete-line grammar as
/// [`events_of`], a torn tail not read. Err names why the file did not open.
pub fn latest_rows(path: &Path) -> Result<BTreeMap<String, Map<String, Value>>, String> {
    let real = std::fs::canonicalize(path).map_err(|e| strerror(&e))?;
    let file = fleetd_infra::fs::open_no_follow(&real, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| strerror(&e))?;
    if !file.metadata().map_err(|e| strerror(&e))?.is_file() {
        return Err("not a regular file".into());
    }
    let mut reader = BufReader::new(file);
    let (mut rows, mut raw) = (BTreeMap::new(), Vec::new());
    loop {
        let got = read_bounded_line(&mut reader, &mut raw).map_err(|e| strerror(&e))?;
        if got == 0 || raw.last() != Some(&b'\n') {
            break;
        }
        if let Some(row) = row_of(&raw[..raw.len() - 1]) {
            let id = match &row["id"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            rows.insert(id, row);
        }
    }
    Ok(rows)
}

/// Python's `exc.strerror`: the OS message without Rust's " (os error N)".
fn strerror(e: &std::io::Error) -> String {
    let text = e.to_string();
    text.split(" (os error").next().unwrap_or(&text).to_string()
}

/// gen3 burndowntick `figures`: one project's figures over (`since`, `now`].
pub fn figures(path: &Path, since: f64, now: f64) -> Result<Map<String, Value>, String> {
    let (events, status, size) = events_of(path)?;
    let m = measure(&events, now, since);
    let open = status.values().filter(|s| s.as_str().is_some_and(|s| OPEN.contains(&s))).count() as i64;
    let (opened, closed) = (m["opened"].as_i64().unwrap_or(0), m["closed"].as_i64().unwrap_or(0));
    let fold_open = m["open"].as_i64().unwrap_or(0);
    let mut out = Map::new();
    out.insert("open".into(), json!(open));
    out.insert("opened".into(), json!(opened));
    out.insert("closed".into(), json!(closed));
    out.insert("net".into(), json!(opened.saturating_sub(closed)));
    out.insert("problems".into(), json!(status.len()));
    out.insert("fold_open".into(), json!(fold_open));
    out.insert("unknown".into(), m["unknown"].clone());
    out.insert("orphan_closes".into(), m["orphan_closes"].clone());
    out.insert("ledger".into(), json!(path.to_string_lossy()));
    out.insert("ledger_bytes".into(), json!(size));
    if fold_open != open {
        out.insert("disagree".into(), json!(format!("the event fold reads {fold_open} open, the latest statuses {open}")));
    }
    Ok(out)
}

/// Route lookup inside `ledger-routes.json`: exact project id first, else a unique route whose `prefix` matches
/// `project` (so a carried-over route keyed under a new project id still resolves when called with its prefix, while
/// shared `keep_numbers` prefixes fail closed).
fn route_ledger(doc: &Value, project: &str) -> Option<PathBuf> {
    let projects = doc.get("projects")?.as_object()?;
    if let Some(path) = projects
        .get(project)
        .and_then(|r| r.get("ledger"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(path);
    }
    let mut matched: Option<PathBuf> = None;
    for route in projects.values() {
        if route.get("prefix").and_then(Value::as_str) != Some(project) {
            continue;
        }
        let Some(path) = route.get("ledger").and_then(Value::as_str).map(PathBuf::from).filter(|p| p.is_absolute()) else {
            continue;
        };
        match &matched {
            None => matched = Some(path),
            Some(prev) if *prev == path => {}
            Some(_) => return None,
        }
    }
    matched
}

/// gen3 burndowntick `ledger_path`: the path `<fab home>/_global/ledger-routes.json` routes the project to (by project
/// id, or unique route prefix after a project-id carry-over), else `<fab home>/<project>/tasks.jsonl`.
pub fn ledger_path(fab: &Path, project: &str) -> PathBuf {
    let routed = fleetd_infra::fs::read_no_follow(&fab.join("_global").join("ledger-routes.json"), 1 << 22, false)
        .ok()
        .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|doc| route_ledger(&doc, project));
    routed.unwrap_or_else(|| fab.join(project).join("tasks.jsonl"))
}

/// `ledger_path` using the fleet registry under `root` to canonicalize aliases, retired successors, and checkout
/// basenames to project id before consulting `ledger-routes.json`.
pub fn ledger_path_in(fab: &Path, root: &Path, project: &str) -> PathBuf {
    let routes_doc = fleetd_infra::fs::read_no_follow(&fab.join("_global").join("ledger-routes.json"), 1 << 22, false)
        .ok()
        .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok());
    let canonical = crate::custodyserve::project_key(root, Some(project));
    if let Some(doc) = routes_doc.as_ref() {
        if let Some(path) = route_ledger(doc, project) {
            return path;
        }
        if let Some(key) = canonical.as_deref() {
            if let Some(path) = route_ledger(doc, key) {
                return path;
            }
            if let Some(projects) = doc.get("projects").and_then(Value::as_object) {
                let mut matched: Option<PathBuf> = None;
                for (rkey, route) in projects {
                    if crate::custodyserve::project_key(root, Some(rkey)).as_deref() != Some(key) {
                        continue;
                    }
                    let Some(path) = route.get("ledger").and_then(Value::as_str).map(PathBuf::from).filter(|p| p.is_absolute()) else {
                        continue;
                    };
                    match &matched {
                        None => matched = Some(path),
                        Some(prev) if *prev == path => {}
                        Some(_) => {
                            matched = None;
                            break;
                        }
                    }
                }
                if let Some(path) = matched {
                    return path;
                }
            }
        }
    }
    if let Some(key) = canonical.as_deref().filter(|k| *k != project) {
        let canon_path = fab.join(key).join("tasks.jsonl");
        let raw_path = fab.join(project).join("tasks.jsonl");
        if !canon_path.exists() && raw_path.exists() {
            return raw_path;
        }
        return canon_path;
    }
    fab.join(project).join("tasks.jsonl")
}

/// Every day row in the file, oldest first; a line that is not one is skipped.
pub fn rows(path: &Path) -> Vec<Map<String, Value>> {
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(path, 1 << 30, false) else { return Vec::new() };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| serde_json::from_str::<Map<String, Value>>(l).ok())
        .filter(|r| r.get("schema").and_then(Value::as_str) == Some(SCHEMA) && r.get("day").is_some_and(Value::is_string))
        .collect()
}

fn local(zone: &Zone, t: f64) -> (i64, i64, i64, i64, i64, i64) {
    let secs = if t.is_finite() { t.floor() as i64 } else { 0 };
    let off = zone.offset_at(secs);
    let (y, m, d) = zone.date_at(secs);
    let sod = secs.saturating_add(off).rem_euclid(86400);
    (y, m, d, sod / 3600, (sod % 3600) / 60, off)
}

fn zone_name(off: i64) -> String {
    if off == 0 {
        return "UTC".into();
    }
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60)
}

/// The local day of `now` (gen3 `day_of`: %Y-%m-%d in time.localtime).
pub fn day_of(zone: &Zone, now: f64) -> String {
    let (y, m, d, ..) = local(zone, now);
    format!("{y:04}-{m:02}-{d:02}")
}

/// gen3 burndowntick `line`.
pub fn line(zone: &Zone, row: &Map<String, Value>) -> String {
    let t = row.get("total");
    let i = |k: &str| t.and_then(|v| v.get(k)).and_then(Value::as_i64).unwrap_or(0);
    let since = row.get("since").and_then(Value::as_f64).unwrap_or(0.0);
    let (y, m, d, hh, mm, off) = local(zone, since);
    format!(
        "{} open; opened {}, closed {}, net {:+} since {y:04}-{m:02}-{d:02} {hh:02}:{mm:02} {}",
        i("open"),
        i("opened"),
        i("closed"),
        i("net"),
        zone_name(off)
    )
}

/// gen3 burndowntick `tick`: (rc, what it says, the day row). Writes at most one row per local day, under the day file's
/// writer lock (`<file>.lock`) with its FLCHAIN2 seal (gen3 ledgerfile.locked, append_unlocked).
pub fn tick(path: &Path, projects: &[String], fab: &Path, now: f64, zone: &Zone) -> (i32, String, Option<Map<String, Value>>) {
    tick_with(path, projects, fab, None, now, zone)
}

/// [`tick`] resolving each project through the fleet registry under `root` before `ledger-routes.json`.
pub fn tick_in(path: &Path, projects: &[String], fab: &Path, root: &Path, now: f64, zone: &Zone) -> (i32, String, Option<Map<String, Value>>) {
    if !crate::custodyserve::has_registry(root) {
        return tick(path, projects, fab, now, zone);
    }
    tick_with(path, projects, fab, Some(root), now, zone)
}

fn tick_with(path: &Path, projects: &[String], fab: &Path, root: Option<&Path>, now: f64, zone: &Zone) -> (i32, String, Option<Map<String, Value>>) {
    let day = day_of(zone, now);
    if let Some(dir) = path.parent() {
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    }
    let Ok(_held) = chain::lock(path, Instant::now() + LOCK_WAIT, Duration::from_millis(5)) else {
        return (3, format!("burndown: {}'s lock could not be had; nothing written", path.display()), None);
    };
    let before = rows(path);
    if before.iter().any(|r| r["day"].as_str() == Some(day.as_str())) {
        return (0, format!("burndown: {day} already has its row in {}; nothing written", path.display()), None);
    }
    let last_at = before.last().and_then(|r| r.get("at")).and_then(num);
    let since = last_at.filter(|a| *a < now).unwrap_or(now - DAY_S);
    let mut per = Map::new();
    for project in projects {
        let ledger = match root {
            Some(r) => ledger_path_in(fab, r, project),
            None => ledger_path(fab, project),
        };
        match figures(&ledger, since, now) {
            Ok(f) => {
                per.insert(project.clone(), Value::Object(f));
            }
            Err(why) => {
                return (3, format!("burndown: project {project}'s ledger is unreadable ({why}); nothing written"), None);
            }
        }
    }
    let mut total = Map::new();
    for k in FIGURES {
        total.insert(k.into(), json!(per.values().map(|p| p[k].as_i64().unwrap_or(0)).fold(0i64, i64::saturating_add)));
    }
    let mut row = Map::new();
    row.insert("schema".into(), json!(SCHEMA));
    row.insert("day".into(), json!(day));
    row.insert("at".into(), json!(now));
    row.insert("since".into(), json!(since));
    row.insert("tz".into(), json!(zone_name(local(zone, now).5)));
    row.insert("projects".into(), Value::Object(per));
    row.insert("total".into(), Value::Object(total));
    let mut bytes = serde_json::to_vec(&row).unwrap_or_default();
    bytes.push(b'\n');
    if bytes.len() > MAX_EVENT_BYTES || chain::append_bytes(path, &mut None, &bytes).is_err() {
        return (3, format!("burndown: the day row did not append to {}", path.display()), None);
    }
    let said = format!("burndown: {day} written to {}; {}", path.display(), line(zone, &row));
    (0, said, Some(row))
}

/// gen3 burndowntick `week`: the last `days` day rows and the reading over them.
pub fn week(path: &Path, days: usize) -> Value {
    let all = rows(path);
    let got: Vec<_> = all[all.len().saturating_sub(days)..].to_vec();
    if got.is_empty() {
        return json!({"rows": [], "days": 0, "burns_down": null});
    }
    let open = |r: &Map<String, Value>| r.get("total").and_then(|t| t.get("open")).and_then(Value::as_i64).unwrap_or(0);
    let sum = |k: &str| got[1..].iter().map(|r| r.get("total").and_then(|t| t.get(k)).and_then(Value::as_i64).unwrap_or(0)).fold(0i64, i64::saturating_add);
    let (first, last) = (open(&got[0]), open(&got[got.len() - 1]));
    json!({"rows": got, "days": got.len(), "open_first": first, "open_last": last, "change": last.saturating_sub(first),
           "opened": sum("opened"), "closed": sum("closed"),
           "burns_down": if got.len() > 1 { json!(last < first) } else { Value::Null }})
}

/// gen3 burndowntick `render_week`.
pub fn render_week(zone: &Zone, w: &Value) -> String {
    let Some(rows) = w["rows"].as_array().filter(|r| !r.is_empty()) else { return "burndown: no day row yet".into() };
    let mut out: Vec<String> = rows
        .iter()
        .filter_map(Value::as_object)
        .map(|r| format!("{}  {}", r.get("day").and_then(Value::as_str).unwrap_or(""), line(zone, r)))
        .collect();
    match w["burns_down"].as_bool() {
        None => out.push("burn-down: one day on file; the week's reading needs a second day row".into()),
        Some(down) => out.push(format!(
            "burn-down over {} days: open {} -> {} ({:+}); {}",
            w["days"],
            w["open_first"],
            w["open_last"],
            w["change"].as_i64().unwrap_or(0),
            if down { "burning down" } else { "not burning down" }
        )),
    }
    out.join("\n")
}

use std::os::unix::fs::DirBuilderExt;

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn burndown_week_and_line_do_not_panic_on_missing_total() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-burndown-w2-total-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("days.jsonl");
        let bad = json!({"schema": SCHEMA, "day": "2026-12-10"});
        std::fs::write(&path, format!("{bad}\n")).unwrap();
        let w = week(&path, 7);
        let rendered = render_week(&Zone::utc(), &w);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(w["days"].as_u64(), Some(1));
        assert!(rendered.contains("2026-12-10"), "rendered: {rendered}");
    }

    #[test]
    fn burndown_zone_name_handles_i64_min_without_overflow() {
        let z = zone_name(i64::MIN);
        assert!(z.starts_with("UTC-"), "unexpected zone_name: {z}");
        let d = day_of(&Zone::utc(), f64::NAN);
        assert_eq!(d, "1970-01-01");
    }

    #[test]
    fn burndown_latest_rows_rejects_fifo_without_hanging() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-burndown-w2-fifo-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("tasks.jsonl");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_bg = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(latest_rows(&fifo_bg));
        });
        let got = rx.recv_timeout(Duration::from_secs(1));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        let res = got.expect("latest_rows must not hang on a FIFO");
        assert!(res.is_err(), "latest_rows must reject a FIFO");
    }

    #[test]
    fn burndown_events_of_skips_oversized_line_and_reads_next_row() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-burndown-w2-bigline-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.jsonl");
        let mut body = vec![b'a'; MAX_EVENT_BYTES + 128];
        body.push(b'\n');
        let valid = json!({"id": "task/1", "status": "open", "ts": 100.0});
        body.extend_from_slice(format!("{valid}\n").as_bytes());
        std::fs::write(&path, &body).unwrap();
        let got = events_of(&path);
        let _ = std::fs::remove_dir_all(&dir);
        let (events, status, _) = got.expect("events_of should succeed");
        assert_eq!(events.len(), 1);
        assert!(status.contains_key("task/1"));
    }
}
