//! What the Activity chart draws beside the chat store's document: which project each agent belongs to, the plain words
//! for fleet's own kinds of work, and the lane view's series from the lane-capacity ledger the bones clock writes
//! (fleetd_bones::lanecap_sample, one row a minute). A lane is one agent's own turn or one helper of it.
//!
//! One word, one meaning: a project's name and colour are the same in both views of the chart, and both read the project
//! from the ledger's row (the seat register's, else the seat's own memo), else from the seat's register record.

use crate::backing::{read_cached_bounded_bytes, PageData};
use fleetd_seats::wake::{read::rest_record_in, Reader};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A seat allowed this many lanes or more has no real limit (an owner override such as 400 means "do not cap").
const NO_LIMIT_LANES: i64 = 100;
/// A newest sample older than this is not "now".
const NOW_S: f64 = 300.0;
/// The rows held: the chart's 48 h and a little before it.
const HOLD_S: f64 = 50.0 * 3600.0;

/// Project colours (assets/console_look.css). Given out by the project's name in alphabetical order, so both views agree.
const PROJECT_COLORS: [&str; 12] = [
    "var(--p1)", "var(--p2)", "var(--p3)", "var(--p4)", "var(--p5)", "var(--p6)", "var(--p7)", "var(--p8)", "var(--p9)", "var(--p10)",
    "var(--p11)", "var(--p12)",
];
/// The ledger the bones clock writes (fleetd_bones::lanecap_sample::LEDGER).
const LEDGER: &str = "lane-capacity.jsonl";
const FLEET: &str = "fleet";
const FLEET_COLOR: &str = "var(--w2)";
const SMALL_COLOR: &str = "var(--p-small)";
/// A project with at least this share of the page's measure (agents' half hours, lanes run, claimed core-time) is big
/// enough to follow by eye and takes a hue; the rest share the quiet tone.
pub(crate) const BIG_SHARE: f64 = 0.03;

/// The projects (fleet aside) with at least [`BIG_SHARE`] of the agents' working half hours or of the lanes run.
fn big_projects(doc: &Value, project_of: &BTreeMap<String, String>, sampled: &[Row]) -> BTreeSet<String> {
    let mut agents: BTreeMap<&str, f64> = BTreeMap::new();
    let quiet = doc.get("categories").and_then(Value::as_array).and_then(|c| c.iter().position(|c| c.get("key").and_then(Value::as_str) == Some("quiet")));
    for (seat, row) in doc.get("grid").and_then(Value::as_object).into_iter().flatten() {
        let n = row.as_array().into_iter().flatten().filter_map(Value::as_u64).filter(|i| Some(*i as usize) != quiet).count();
        *agents.entry(project_of.get(seat).map_or("", String::as_str)).or_default() += n as f64;
    }
    let mut lanes: BTreeMap<&str, f64> = BTreeMap::new();
    for s in sampled.iter().flat_map(|r| &r.seats) {
        *lanes.entry(s.project.as_str()).or_default() += s.running as f64;
    }
    [agents, lanes]
        .iter()
        .flat_map(|m| {
            let all: f64 = m.values().sum();
            m.iter().filter(move |(p, n)| **p != FLEET && all > 0.0 && **n / all >= BIG_SHARE).map(|(p, _)| (*p).to_owned())
        })
        .collect()
}

/// Fleet's kinds of work in plain words: (key, label, what counts, the chat reader's categories in it, colour).
const KINDS: [(&str, &str, &str, &[&str], &str); 5] = [
    ("building", "building", "posts about writing or porting fleet's own code", &["build"], "var(--w1)"),
    ("fixing", "fixing breakage", "posts about something that broke: a regression, an old-release fix, or the machine itself (load, disk, memory, hooks, proxy)", &["regress", "legacy", "hub"], "var(--w2)"),
    ("landing", "landing & release", "posts about getting finished work onto the main branch and releasing it", &["land"], "var(--w3)"),
    ("reviewing", "reviewing", "posts reading, checking or agreeing on another agent's work", &["review"], "var(--w4)"),
    ("coordinating", "coordinating", "posts handing out work, asking, planning and reporting", &["coord", "other"], "var(--w5)"),
];

/// The colour of a category the regrouped document names; None for a key it did not make.
pub(crate) fn color_of(key: &str) -> Option<&'static str> {
    if key == "quiet" {
        return Some("var(--c-quiet)");
    }
    if let Some(n) = key.strip_prefix("p").and_then(|k| k.split_once(':')).and_then(|(n, _)| n.parse::<usize>().ok()) {
        return Some(PROJECT_COLORS.get(n).copied().unwrap_or(SMALL_COLOR));
    }
    KINDS.iter().find(|(k, ..)| *k == key).map(|k| k.4)
}

/// What counts in a category of the regrouped document: the hover's words. Written here rather than carried in the facts,
/// which a reader who has not signed in gets with their prose removed.
pub(crate) fn about(key: &str, label: &str) -> Option<String> {
    if key == "quiet" {
        return Some("agents that are up but posted nothing: idle, out of credit, or working without saying so".into());
    }
    if key.contains(':') {
        return Some(format!("agents of the {label} project that posted"));
    }
    KINDS.iter().find(|k| k.0 == key).map(|k| format!("fleet: {}", k.2))
}

/// The page's own token for a colour word the facts carry, never the word itself.
pub(crate) fn project_color(word: &str) -> &'static str {
    PROJECT_COLORS.iter().chain([&FLEET_COLOR, &SMALL_COLOR]).find(|c| **c == word).copied().unwrap_or("var(--mut)")
}

/// One colour per name, in `names`' order, under the console's one project rule: "fleet" is the work blue; of the
/// rest, each project in `big` takes the next hue in alphabetical order and every other shares the quiet tone. The
/// Activity chart's two views and the Nodes page's project colouring all read this, so a project keeps its colour.
pub(crate) fn project_colours(names: &[String], big: &BTreeSet<String>) -> Vec<&'static str> {
    let mut hue = 0;
    names
        .iter()
        .map(|p| {
            if p == FLEET {
                FLEET_COLOR
            } else if !big.contains(p) {
                SMALL_COLOR
            } else {
                hue += 1;
                PROJECT_COLORS[(hue - 1) % PROJECT_COLORS.len()]
            }
        })
        .collect()
}

/// The register's project word as the page says it: fleet's own rooms and lanes are all "fleet".
pub(crate) fn project_name(word: &str) -> String {
    match word {
        "" | "-" => "no project".into(),
        w if w == FLEET || w.starts_with("fleet-") => FLEET.into(),
        w => w.to_owned(),
    }
}

#[derive(Clone)]
struct Seat {
    seat: String,
    project: String,
    running: i64,
    allowed: i64,
}

#[derive(Clone)]
struct Row {
    at: f64,
    seats: Vec<Seat>,
}

/// The ledger's rows so far, so a draw parses only what was appended since the last one (the ring is megabytes).
#[derive(Default)]
struct Held {
    path: PathBuf,
    ino: u64,
    off: u64,
    rows: Vec<Row>,
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);

fn parse(line: &[u8]) -> Option<Row> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let at = v.get("at")?.as_f64()?;
    let seats = v
        .get("seats")?
        .as_array()?
        .iter()
        .filter_map(|e| {
            Some(Seat {
                seat: e.get(0)?.as_str()?.to_owned(),
                project: project_name(e.get(1)?.as_str()?),
                running: e.get(3)?.as_i64()?.max(0),
                allowed: e.get(4)?.as_i64()?.max(0),
            })
        })
        .collect();
    Some(Row { at, seats })
}

fn rows(path: &Path, now: f64) -> Result<Vec<Row>, String> {
    let why = |e: std::io::Error| format!("the lane ledger did not read: {e}");
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(why)?;
    let meta = file.metadata().map_err(why)?;
    let mut lock = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let held = lock.get_or_insert_with(Held::default);
    if held.path != path || held.ino != meta.ino() || held.off > meta.len() {
        *held = Held { path: path.to_owned(), ino: meta.ino(), off: 0, rows: Vec::new() };
    }
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(held.off)).map_err(why)?;
    file.take(32 << 20).read_to_end(&mut bytes).map_err(why)?;
    let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    held.rows.extend(bytes[..end].split(|b| *b == b'\n').filter_map(parse));
    held.off += end as u64;
    held.rows.retain(|r| r.at >= now - HOLD_S);
    Ok(held.rows.clone())
}

/// The times a seat was paused, from its rest record under a pre-resolved rest directory (avoids re-reading
/// `settings.json` per seat on every `/activity` and `/progress` build): the newest pause is the only one kept.
fn pause_in(rest_dir: &Path, seat: &str) -> Option<(f64, f64)> {
    let Reader::Read(rec) = rest_record_in(rest_dir, seat) else { return None };
    let ended = rec.ended.as_ref().map(|e| serde_json::to_value(e).ok().and_then(|v| v.get("at").and_then(Value::as_f64)).unwrap_or(rec.at));
    let to = [ended, rec.until].into_iter().flatten().fold(f64::INFINITY, f64::min);
    Some((rec.at, to))
}

/// {project: (lanes running, lanes allowed)}.
type ByProject = BTreeMap<String, (i64, i64)>;

/// The lane view's series over the chart's own buckets. A bucket with no sample is null, never 0.
fn lanes(global: &Path, buckets: &[i64], bucket_s: i64, now: f64, colors: &BTreeMap<String, &'static str>, sampled: &[Row]) -> Value {
    let rest_dir = crate::seat_rest::cached_rest_dir(global);
    let pauses: BTreeMap<&str, (f64, f64)> = sampled
        .iter()
        .flat_map(|r| r.seats.iter().map(|s| s.seat.as_str()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|seat| pause_in(&rest_dir, seat).map(|p| (seat, p)))
        .collect();
    let mut unlimited = BTreeSet::new();
    let mut paused = BTreeSet::new();
    // One sample as {project: (running, allowed)}.
    let mut by_project = |r: &Row| {
        let mut out = ByProject::new();
        for s in &r.seats {
            let resting = pauses.get(s.seat.as_str()).is_some_and(|(from, to)| r.at >= *from && r.at < *to);
            let no_limit = s.allowed >= NO_LIMIT_LANES;
            if no_limit {
                unlimited.insert(s.seat.clone());
            }
            if resting {
                paused.insert(s.seat.clone());
            }
            let allowed = if no_limit || resting { s.running } else { s.allowed };
            let e = out.entry(s.project.clone()).or_default();
            e.0 += s.running;
            e.1 += allowed;
        }
        out
    };
    let mut sums: Vec<(usize, ByProject)> = buckets.iter().map(|_| (0, ByProject::new())).collect();
    for r in sampled {
        let at = r.at as i64;
        let Some(i) = buckets.iter().rposition(|b| *b <= at).filter(|i| at < buckets[*i] + bucket_s) else { continue };
        sums[i].0 += 1;
        for (p, (run, allowed)) in by_project(r) {
            let e = sums[i].1.entry(p).or_default();
            e.0 += run;
            e.1 += allowed;
        }
    }
    let newest = sampled.last();
    let latest = newest.map(&mut by_project).unwrap_or_default();
    let names: BTreeSet<&String> = sums.iter().flat_map(|(_, m)| m.keys()).chain(latest.keys()).collect();
    let mean = |i: usize, f: &dyn Fn(&ByProject) -> i64| (sums[i].0 > 0).then(|| f(&sums[i].1) as f64 / sums[i].0 as f64);
    let mut projects: Vec<(f64, Value)> = names
        .into_iter()
        .map(|p| {
            let run: Vec<Option<f64>> = (0..buckets.len()).map(|i| mean(i, &|m| m.get(p).map_or(0, |v| v.0))).collect();
            let total: f64 = run.iter().flatten().sum();
            let color = if p == FLEET { FLEET_COLOR } else { colors.get(p).copied().unwrap_or("var(--mut)") };
            let at_now = latest.get(p).copied().unwrap_or_default();
            (total, json!({"name": p, "color": color, "running": run, "now_running": at_now.0, "now_allowed": at_now.1}))
        })
        .collect();
    // fleet at the foot, then the busiest.
    projects.sort_by(|a, b| (b.1["name"] == FLEET).cmp(&(a.1["name"] == FLEET)).then(b.0.total_cmp(&a.0)));
    let allowed: Vec<Option<f64>> = (0..buckets.len()).map(|i| mean(i, &|m| m.values().map(|v| v.1).sum())).collect();
    json!({
        "ok": true,
        "buckets": buckets,
        "projects": projects.into_iter().map(|p| p.1).collect::<Vec<_>>(),
        "allowed": allowed,
        "newest_at": newest.map(|r| r.at),
        "newest_is_now": newest.is_some_and(|r| now - r.at <= NOW_S),
        "unlimited": unlimited,
        "paused": paused,
    })
}

/// A seat's project from its register record, for a seat the ledger does not carry (stat-cached via
/// `read_cached_bounded_bytes` so settled seat records cost 0 rchar on warm `/activity` and `/progress` refills).
fn registered(global: &Path, state_root: &Path, seat: &str) -> Option<String> {
    if seat.contains(['/', '\\']) || seat.starts_with('.') {
        return None;
    }
    let bytes = read_cached_bounded_bytes(&fleetd_seats::record::record_file(global, state_root, seat), 1 << 20).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).map(project_name)
}

/// Rewrite the chat reader's document into the page's words: fleet's seats by kind of work, every other project's seats
/// under its own name, quiet on top. Kinds and projects nobody was in are left out.
fn regroup(doc: &Value, project_of: &BTreeMap<String, String>, names: &[String], colors: &[&str]) -> Option<Value> {
    let grid = doc.get("grid")?.as_object().filter(|g| !g.is_empty())?;
    let n = doc.get("buckets")?.as_array()?.len();
    let old: Vec<&str> = doc.get("categories")?.as_array()?.iter().map(|c| c.get("key").and_then(Value::as_str).unwrap_or("")).collect();
    // No spaces in a key: it must survive the signed-out reading as a name.
    // The key carries the colour's place in the palette.
    let project_key = |p: &str| {
        let color = names.iter().position(|c| c == p).map_or(SMALL_COLOR, |i| colors[i]);
        let at = PROJECT_COLORS.iter().position(|c| *c == color).unwrap_or(PROJECT_COLORS.len());
        format!("p{at}:{}", p.replace(' ', "_"))
    };
    let key_of = |seat: &str, idx: usize| -> String {
        let cat = old.get(idx).copied().unwrap_or("quiet");
        if cat == "quiet" {
            return "quiet".into();
        }
        match project_of.get(seat).map(String::as_str) {
            Some(p) if p != FLEET => project_key(p),
            _ => KINDS.iter().find(|k| k.3.contains(&cat)).map_or("coordinating", |k| k.0).to_owned(),
        }
    };
    let mut stack: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut share: BTreeMap<&str, BTreeMap<String, u64>> = BTreeMap::new();
    for (seat, row) in grid {
        for (i, v) in row.as_array().into_iter().flatten().take(n).enumerate() {
            let Some(idx) = v.as_u64() else { continue };
            let key = key_of(seat, idx as usize);
            stack.entry(key.clone()).or_insert_with(|| vec![0; n])[i] += 1;
            *share.entry(seat).or_default().entry(key).or_default() += 1;
        }
    }
    let total = |k: &str| stack.get(k).map_or(0, |c| c.iter().sum::<u64>());
    let mut categories: Vec<Value> = KINDS
        .iter()
        .filter(|k| total(k.0) > 0)
        .map(|k| json!({"key": k.0, "label": k.1}))
        .collect();
    let mut others: Vec<&String> = stack.keys().filter(|k| k.contains(':')).collect();
    others.sort_by(|a, b| total(b).cmp(&total(a)).then_with(|| a.cmp(b)));
    for k in others {
        let name = k.split_once(':').map_or("", |p| p.1);
        categories.push(json!({"key": k, "label": name.replace('_', " ")}));
    }
    if total("quiet") > 0 {
        categories.push(json!({"key": "quiet", "label": "quiet"}));
    }
    let seats: Vec<Value> = doc
        .get("seats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| {
            let mut s = s.clone();
            let name = s.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
            if let Some(mine) = share.get(name.as_str()) {
                let present: u64 = mine.values().sum();
                let parts: Map<String, Value> =
                    mine.iter().map(|(k, v)| (k.clone(), json!(*v as f64 / present.max(1) as f64))).collect();
                s["share"] = Value::Object(parts);
            }
            s["project"] = project_of.get(&name).map_or(Value::Null, |p| json!(p));
            s
        })
        .collect();
    let mut out = doc.clone();
    out["categories"] = Value::Array(categories);
    out["stack"] = json!(stack);
    out["seats"] = Value::Array(seats);
    out.as_object_mut()?.remove("grid");
    Some(out)
}

/// Add the lane view to the page's reading, and name the agents view's projects. `global` is fleet's global dir.
pub(crate) fn enrich(data: &mut PageData, global: &Path, state_root: &Path) {
    let Some(doc) = data.facts.get("activity").and_then(|a| a.get("doc")).filter(|d| d.is_object()).cloned() else {
        return;
    };
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
    let sampled = rows(&global.join(".state").join(LEDGER), now);
    let mut project_of: BTreeMap<String, String> = BTreeMap::new();
    for r in sampled.iter().flatten() {
        for s in &r.seats {
            project_of.insert(s.seat.clone(), s.project.clone());
        }
    }
    for seat in doc.get("grid").and_then(Value::as_object).into_iter().flat_map(|g| g.keys()) {
        if !project_of.contains_key(seat) {
            // A seat nothing records: fleet's own if its name says so, else said to have no project.
            let p = registered(global, state_root, seat).unwrap_or_else(|| project_name(if seat.starts_with("fleet-") { seat } else { "" }));
            project_of.insert(seat.clone(), p);
        }
    }
    let names: Vec<String> =
        project_of.values().filter(|p| *p != FLEET).cloned().collect::<BTreeSet<_>>().into_iter().collect();
    // A hue is for a project big enough to follow by eye (3% of the agents' time or of the lanes run); the rest share one
    // quiet tone, each still its own band under its own name. So few colours hold, the same in both views.
    let big = big_projects(&doc, &project_of, sampled.as_deref().unwrap_or_default());
    let colors: Vec<&'static str> = project_colours(&names, &big);
    let by_name: BTreeMap<String, &'static str> = names.iter().cloned().zip(colors.iter().copied()).collect();
    let buckets: Vec<i64> = doc.get("buckets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect();
    let bucket_s = doc.get("bucket_s").and_then(Value::as_i64).unwrap_or(1800);
    let view = match &sampled {
        Ok(rows) => lanes(global, &buckets, bucket_s, now, &by_name, rows),
        Err(why) => json!({"ok": false, "why": why}),
    };
    data.facts.insert("lanes".into(), view);
    if let Some(named) = regroup(&doc, &project_of, &names, &colors) {
        if let Some(activity) = data.facts.get_mut("activity") {
            activity["doc"] = named;
        }
    }
}
