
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
const MAX_EVENT_BYTES: usize = 64 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(30);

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

/// The fleet's own task record, read once a pass: each task row's events and latest status, by the project it is in now
/// ("" for a row that names none).
struct Native {
    path: PathBuf,
    by_project: BTreeMap<String, LedgerRead>,
}

/// The record under the fleet's global dir, or None on a host that has written none yet. native-only: each row's
/// history, line by line, which no fold keeps; a project it holds no row of is read from its routed ledger
fn native(root: &Path) -> Result<Option<Native>, String> {
    use fleetd_infra::reading::{read, written_at, Unread};
    let path = root.join(crate::settings::Settings::load(root)?.ledger_file);
    match read(&path, 0.0, None, written_at) {
        Ok(_) => {}
        Err(Unread::Absent(_)) => return Ok(None),
        Err(why) => return Err(why.into()),
    }
    let file = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true).map_err(|e| format!("{}: {e}", path.display()))?;
    let size = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?.len();
    let (mut reader, mut raw, mut line) = (BufReader::new(file), Vec::new(), 0usize);
    // A row keeps the project it was moved to: its whole history counts there.
    let mut rows: BTreeMap<String, (String, bool, Vec<Event>)> = BTreeMap::new();
    loop {
        let got = read_bounded_line(&mut reader, &mut raw).map_err(|e| format!("{}: {e}", path.display()))?;
        if got == 0 || raw.last() != Some(&b'\n') {
            break;
        }
        line += 1;
        let Some(row) = row_of(&raw[..raw.len() - 1]) else { continue };
        if row.get("kind").and_then(Value::as_str) != Some("task") {
            continue;
        }
        let Some(id) = row["id"].as_str().map(str::to_owned) else { continue };
        let open = OPEN.contains(&crate::record::status(&row));
        let at = truthy(row.get("at")).or(row.get("created")).cloned().unwrap_or(Value::Null);
        let event = |kind, ts: Value, tag: &str| Event { problem: id.clone(), kind, ts, id: format!("{id}#{line}{tag}") };
        let first = !rows.contains_key(&id);
        let held = rows.entry(id.clone()).or_insert_with(|| (String::new(), true, Vec::new()));
        if first {
            held.2.push(event("opened", truthy(row.get("created")).cloned().unwrap_or_else(|| at.clone()), "o"));
        }
        if held.1 != open {
            held.2.push(event(if open { "reopened" } else { "closed" }, at, ""));
        }
        let project = crate::record::s(&row, "project").trim();
        held.0 = if project.is_empty() { crate::record::s(&row, "about").trim() } else { project }.to_owned();
        held.1 = open;
    }
    let mut by_project: BTreeMap<String, LedgerRead> = BTreeMap::new();
    for (id, (project, open, events)) in rows {
        let read = by_project.entry(project).or_insert_with(|| (Vec::new(), BTreeMap::new(), size));
        read.0.extend(events);
        read.1.insert(id, json!(if open { "open" } else { "closed" }));
    }
    Ok(Some(Native { path, by_project }))
}

impl Native {
    /// The record's project words that name `project`: the word itself, and any the registry reads as the same project.
    fn words_of<'a>(&'a self, root: &'a Path, project: &'a str) -> impl Iterator<Item = &'a String> + 'a {
        let key = crate::custodyserve::project_key(root, Some(project));
        self.by_project.keys().filter(move |word| {
            word.as_str() == project || (key.is_some() && !word.is_empty() && crate::custodyserve::project_key(root, Some(word)) == key)
        })
    }

    /// `project`'s events and latest statuses, or None when the record holds no row of it.
    fn of(&self, root: &Path, project: &str) -> Option<LedgerRead> {
        let mut out: Option<LedgerRead> = None;
        for word in self.words_of(root, project) {
            let (events, status, size) = &self.by_project[word];
            let sum = out.get_or_insert_with(|| (Vec::new(), BTreeMap::new(), *size));
            sum.0.extend(events.iter().cloned());
            sum.1.extend(status.clone());
        }
        out
    }

    /// The projects a day row counts: those named, each once, though two of its words name it (a named one the record
    /// holds no row of stays, to be read from its own ledger), then every other project the record holds a row of that is
    /// open or moved since `since`, so that none drops out of the figures by silence.
    fn every(&self, root: &Path, projects: &[String], since: f64) -> Vec<String> {
        let mut covered: HashSet<&String> = HashSet::new();
        let mut names = Vec::new();
        for project in projects {
            let words: Vec<&String> = self.words_of(root, project).collect();
            if words.is_empty() || words.iter().any(|w| !covered.contains(w)) {
                names.push(project.clone());
            }
            covered.extend(words);
        }
        for (word, (events, status, _)) in &self.by_project {
            let lives = status.values().any(|s| s.as_str() == Some("open")) || events.iter().any(|e| num(&e.ts).is_some_and(|ts| ts > since));
            if !word.is_empty() && lives && !covered.contains(word) {
                names.push(word.clone());
                covered.extend(self.words_of(root, word));
            }
        }
        // Rows that name no project at all: one line of their own.
        if self.by_project.get("").is_some_and(|(_, status, _)| status.values().any(|s| s.as_str() == Some("open"))) {
            names.push(String::new());
        }
        names
    }
}

fn figures_of((events, status, size): LedgerRead, path: &Path, since: f64, now: f64) -> Result<Map<String, Value>, String> {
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

/// Every day's row in the file, oldest first; a line that is not one is skipped, and a day corrected by a later row
/// (`corrects`) reads as that row.
/// Streams line by line via `fleetd_infra::lines::Lines` with no silent whole-file byte cap.
pub fn rows(path: &Path) -> Vec<Map<String, Value>> {
    // fail-open-allow: burndown::rows returns empty Vec when optional burndown ledger is absent or unreadable
    let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let Ok(meta) = file.metadata() else { return Vec::new() };
    if !meta.is_file() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
        if line.over_long {
            return;
        }
        let text = String::from_utf8_lossy(line.bytes());
        if let Ok(r) = serde_json::from_str::<Map<String, Value>>(text.trim_end_matches('\r')) {
            if r.get("schema").and_then(Value::as_str) == Some(SCHEMA) && r.get("day").is_some_and(Value::is_string) {
                out.push(r);
            }
        }
    });
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    if read.is_err() {
        return Vec::new();
    }
    let mut last: HashMap<String, usize> = HashMap::new();
    for (i, r) in out.iter().enumerate() {
        last.insert(r["day"].as_str().unwrap_or("").to_owned(), i);
    }
    let mut n = 0;
    out.retain(|r| {
        n += 1;
        last[r["day"].as_str().unwrap_or("")] == n - 1
    });
    out.sort_by(|a, b| a["day"].as_str().cmp(&b["day"].as_str()));
    out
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

pub fn day_of(zone: &Zone, now: f64) -> String {
    let (y, m, d, ..) = local(zone, now);
    format!("{y:04}-{m:02}-{d:02}")
}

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

/// [`tick`] over the task record under `root`, the fleet's global dir, resolving each project through its registry.
pub fn tick_in(path: &Path, projects: &[String], fab: &Path, root: &Path, now: f64, zone: &Zone) -> (i32, String, Option<Map<String, Value>>) {
    tick_with(path, projects, fab, Some(root), now, zone)
}

fn tick_with(path: &Path, projects: &[String], fab: &Path, root: Option<&Path>, now: f64, zone: &Zone) -> (i32, String, Option<Map<String, Value>>) {
    let day = day_of(zone, now);
    if let Some(dir) = path.parent() {
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    }
    let _held = match chain::lock_said(path, Instant::now() + LOCK_WAIT, Duration::from_millis(5), "another writer holds it") {
        Ok(held) => held,
        Err(why) => return (3, format!("burndown: {}'s lock could not be had; nothing written: {why}", path.display()), None),
    };
    let before = rows(path);
    if before.iter().any(|r| r["day"].as_str() == Some(day.as_str())) {
        return (0, format!("burndown: {day} already has its row in {}; nothing written", path.display()), None);
    }
    let last_at = before.last().and_then(|r| r.get("at")).and_then(num);
    let since = last_at.filter(|a| *a < now).unwrap_or(now - DAY_S);
    let record = match root.map(native).transpose() {
        Ok(record) => record.flatten(),
        Err(why) => return (3, format!("burndown: the task record is unreadable ({why}); nothing written"), None),
    };
    let mut per = Map::new();
    let named = record.as_ref().zip(root).map_or_else(|| projects.to_vec(), |(rec, r)| rec.every(r, projects, since));
    for project in &named {
        let held = record.as_ref().zip(root).and_then(|(rec, r)| Some((rec, rec.of(r, project)?)));
        let ledger = match (&held, root.filter(|r| crate::custodyserve::has_registry(r))) {
            (Some((rec, _)), _) => rec.path.clone(),
            (None, Some(r)) => ledger_path_in(fab, r, project),
            (None, None) => ledger_path(fab, project),
        };
        let read = held.map_or_else(|| events_of(&ledger), |(_, read)| Ok(read));
        match read.and_then(|read| figures_of(read, &ledger, since, now)) {
            Ok(f) => {
                per.insert(if project.is_empty() { "(none named)".into() } else { project.clone() }, Value::Object(f));
            }
            Err(why) => {
                return (3, format!("burndown: project {project}'s ledger is unreadable ({why}); nothing written"), None);
            }
        }
    }
    let total = total_of(&per);
    let mut row = Map::new();
    row.insert("schema".into(), json!(SCHEMA));
    row.insert("day".into(), json!(day));
    row.insert("at".into(), json!(now));
    row.insert("since".into(), json!(since));
    row.insert("tz".into(), json!(zone_name(local(zone, now).5)));
    row.insert("projects".into(), Value::Object(per));
    row.insert("total".into(), Value::Object(total));
    let mut fixed = Vec::new();
    if let (Some(rec), Some(r)) = (&record, root) {
        fixed = corrected(&before, rec, r);
    }
    for r in fixed.iter().chain([&row]) {
        let mut bytes = serde_json::to_vec(r).unwrap_or_default();
        bytes.push(b'\n');
        if bytes.len() > MAX_EVENT_BYTES || chain::append_bytes(path, &mut None, &bytes).is_err() {
            return (3, format!("burndown: the day row did not append to {}", path.display()), None);
        }
    }
    let recounted = if fixed.is_empty() { String::new() } else { format!("; {} earlier day(s) counted again from the task record", fixed.len()) };
    let said = format!("burndown: {day} written to {}; {}{recounted}", path.display(), line(zone, &row));
    (0, said, Some(row))
}

fn total_of(per: &Map<String, Value>) -> Map<String, Value> {
    FIGURES
        .iter()
        .map(|k| (k.to_string(), json!(per.values().map(|p| p[*k].as_i64().unwrap_or(0)).fold(0i64, i64::saturating_add))))
        .collect()
}

/// The day rows in `before` that counted a ledger nobody had written since the day before while the task record moved,
/// counted again from the record over the same span. Each names what it corrects; a day the record does not reach, and
/// one whose own ledger was still written, stands.
fn corrected(before: &[Map<String, Value>], rec: &Native, root: &Path) -> Vec<Map<String, Value>> {
    let record = json!(rec.path.to_string_lossy());
    let mut out = Vec::new();
    for pair in before.windows(2) {
        let (prior, day) = (&pair[0], &pair[1]);
        let (Some(since), Some(at), Some(projects)) = (day.get("since").and_then(num), day.get("at").and_then(num), day.get("projects").and_then(Value::as_object)) else { continue };
        let mut per = projects.clone();
        let mut was = Vec::new();
        for (project, figures) in projects {
            let unwritten = figures["ledger"] != record && figures["ledger_bytes"].is_number()
                && prior.get("projects").and_then(|p| p.get(project)).is_some_and(|p| p["ledger_bytes"] == figures["ledger_bytes"]);
            let Some((events, _, size)) = unwritten.then(|| rec.of(root, project)).flatten() else { continue };
            let events: Vec<Event> = events.into_iter().filter(|e| num(&e.ts).is_some_and(|ts| ts <= at)).collect();
            if !events.iter().any(|e| num(&e.ts).is_some_and(|ts| ts > since)) {
                continue;
            }
            let status = events.iter().map(|e| (e.problem.clone(), json!(if e.kind == "closed" { "closed" } else { "open" }))).collect();
            if let Ok(again) = figures_of((events, status, size), &rec.path, since, at) {
                was.push(format!("{project}: {} not written that day", figures["ledger"].as_str().unwrap_or("its ledger")));
                per.insert(project.clone(), Value::Object(again));
            }
        }
        if !was.is_empty() {
            let mut row = day.clone();
            row.insert("total".into(), Value::Object(total_of(&per)));
            row.insert("projects".into(), Value::Object(per));
            row.insert("corrects".into(), json!(was.join("; ")));
            out.push(row);
        }
    }
    out
}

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

/// The ledger's weather verdict from the open count at the start (`was`) and end (`now`) of the window: burning down when open shrank (`now < was`), not burning down when it grew (`now > was`), steady when the two meet (`now == was`).
pub fn verdict(was: i64, now: i64) -> &'static str {
    if now < was {
        "burning down"
    } else if now > was {
        "not burning down"
    } else {
        "steady"
    }
}

pub fn render_week(zone: &Zone, w: &Value) -> String {
    let Some(rows) = w["rows"].as_array().filter(|r| !r.is_empty()) else { return "burndown: no day row yet".into() };
    let mut out: Vec<String> = rows
        .iter()
        .filter_map(Value::as_object)
        .map(|r| format!("{}  {}", r.get("day").and_then(Value::as_str).unwrap_or(""), line(zone, r)))
        .collect();
    match w["burns_down"].as_bool() {
        None => out.push("burn-down: one day on file; the week's reading needs a second day row".into()),
        Some(_) => out.push(format!(
            "burn-down over {} days: open {} -> {} ({:+}); {}",
            w["days"],
            w["open_first"],
            w["open_last"],
            w["change"].as_i64().unwrap_or(0),
            verdict(w["open_first"].as_i64().unwrap_or(0), w["open_last"].as_i64().unwrap_or(0))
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
    fn burndown_events_of_rejects_fifo_without_hanging() {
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
            let _ = tx.send(events_of(&fifo_bg));
        });
        let got = rx.recv_timeout(Duration::from_secs(1));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        let res = got.expect("events_of must not hang on a FIFO");
        assert!(res.is_err(), "events_of must reject a FIFO");

        let zone = Zone::utc();
        let wk = |first: i64, last: i64, opened: i64, closed: i64| {
            let row = |d: &str, open: i64| json!({"day": d, "since": 0.0, "at": 86_400.0, "total": {"open": open, "opened": 5, "closed": 10, "net": -5}});
            render_week(&zone, &json!({
                "rows": [row("2026-12-19", first), row("2026-12-26", last)],
                "days": 2, "open_first": first, "open_last": last, "change": last - first,
                "opened": opened, "closed": closed, "burns_down": last < first,
            }))
        };
        assert!(wk(540, 549, 10, 20).contains("open 540 -> 549 (+9); not burning down"));
        assert!(wk(549, 540, 20, 10).contains("open 549 -> 540 (-9); burning down"));
        assert!(wk(540, 540, 5, 10).contains("open 540 -> 540 (+0); steady"));
    }

    /// Native task records carry their project in `project`, or in `about` when `project` is absent or empty.
    #[test]
    fn native_record_counts_tasks_named_by_about_when_project_is_absent_or_empty() {
        let dir = std::env::temp_dir().join(format!("g5-burndown-about-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let fab = dir.join("fab");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&fab).unwrap();
        let now = 1_798_500_000.0;
        let record = [
            json!({"id": "task/1", "kind": "task", "about": "fleet", "state": "open", "created": now - 600.0, "at": now - 600.0}),
            json!({"id": "task/2", "kind": "task", "project": "", "about": "fleet", "state": "active", "created": now - 500.0, "at": now - 500.0}),
            json!({"id": "task/3", "kind": "task", "project": "fleet", "about": "fleet", "state": "open", "created": now - 100_000.0, "at": now - 100_000.0}),
            json!({"id": "task/3", "kind": "task", "about": "fleet", "state": "done", "created": now - 100_000.0, "at": now - 300.0}),
            json!({"id": "task/4", "kind": "task", "about": "other", "state": "open", "created": now - 200.0, "at": now - 200.0}),
        ]
        .iter()
        .map(|r| format!("{r}\n"))
        .collect::<String>();
        std::fs::write(global.join("follow.jsonl"), record).unwrap();
        let days = global.join(".state/burndown/days.jsonl");
        let (rc, said, row) = tick_in(&days, &["fleet".into()], &fab, &global, now, &Zone::utc());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(rc, 0, "{said}");
        let row = row.expect("day row");
        let fleet = &row["projects"]["fleet"];
        assert_eq!(fleet["open"].as_i64(), Some(2), "{row:#?}");
        assert_eq!(fleet["opened"].as_i64(), Some(2), "{row:#?}");
        assert_eq!(fleet["closed"].as_i64(), Some(1), "{row:#?}");
        assert_eq!(fleet["problems"].as_i64(), Some(3), "{row:#?}");
        // A project the setting does not name is counted beside it, and a second word for a named one is not counted twice.
        assert_eq!((row["projects"]["other"]["open"].as_i64(), row["total"]["open"].as_i64()), (Some(1), Some(3)), "{row:#?}");
    }
}
