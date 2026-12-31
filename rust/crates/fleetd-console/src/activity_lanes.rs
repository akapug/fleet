//! What the Activity chart draws beside the chat store's document: which project each agent belongs to, the plain words
//! for fleet's own kinds of work, and the lanes each agent ran and was allowed, half hour by half hour, from the
//! lane-capacity ledger and its roll-up (fleetd_bones::lanecap_sample). The page says a lane is one helper at work; the
//! ledger counts an agent's own turn as one too.
//!
//! One word, one meaning: a project's name and colour are the same in both views of the chart, and both read the project
//! from the ledger's row (the seat register's, else the seat's own memo), else from the seat's register record.
//! ALLOWED is an agent's own limit as it stood then. An agent with no real limit has none, and a limit the record does
//! not say is unknown: neither is ever filled with what the agent ran.

pub(crate) mod member_use;

use crate::backing::{read_cached_bounded_bytes, PageData};
use fleetd_bones::lanecap_sample::{fold, half_hour_of, half_hours, limit_of, rows_since, HalfHour, HALF_HOURS_KEPT, HALF_HOUR_S, LEDGER, NO_LIMIT_LANES};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// A newest sample older than this is not "now".
const NOW_S: f64 = 300.0;

/// Project colours: the twelve hues of assets/console_charts.css, then each of them paler for a name whose hue another
/// name of the same page has.
const PROJECT_COLORS: [&str; 24] = [
    "var(--p1)", "var(--p2)", "var(--p3)", "var(--p4)", "var(--p5)", "var(--p6)", "var(--p7)", "var(--p8)", "var(--p9)", "var(--p10)",
    "var(--p11)", "var(--p12)",
    "color-mix(in oklab,var(--p1),var(--card))", "color-mix(in oklab,var(--p2),var(--card))", "color-mix(in oklab,var(--p3),var(--card))",
    "color-mix(in oklab,var(--p4),var(--card))", "color-mix(in oklab,var(--p5),var(--card))", "color-mix(in oklab,var(--p6),var(--card))",
    "color-mix(in oklab,var(--p7),var(--card))", "color-mix(in oklab,var(--p8),var(--card))", "color-mix(in oklab,var(--p9),var(--card))",
    "color-mix(in oklab,var(--p10),var(--card))", "color-mix(in oklab,var(--p11),var(--card))", "color-mix(in oklab,var(--p12),var(--card))",
];
const HUES: usize = 12;
/// Where the name hash starts. Any number would do; this one gives twelve projects of an installation twelve hues.
const HUE_SEED: u32 = 42_624;
pub(crate) const FLEET: &str = "fleet";
const FLEET_COLOR: &str = "var(--w2)";
/// The band of everything too small to follow by eye.
pub(crate) const REST_COLOR: &str = "var(--c-quiet)";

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
        return PROJECT_COLORS.get(n).copied();
    }
    KINDS.iter().find(|(k, ..)| *k == key).map(|k| k.4)
}

/// What counts in a category of the regrouped document: the hover's words. Written here rather than carried in the facts,
/// which a reader who has not signed in gets with their prose removed.
pub(crate) fn about(key: &str, label: &str) -> Option<String> {
    if key == "quiet" {
        return Some("agents that are up but posted nothing: idle, out of credit, or burning without saying so".into());
    }
    if key.contains(':') {
        return Some(format!("agents of the {label} project that posted"));
    }
    KINDS.iter().find(|k| k.0 == key).map(|k| format!("fleet: {}", k.2))
}

/// The console's one project rule: "fleet" is the work blue, and every other project has the hue its own name gives it, so
/// it wears the same one on every page and in every range. Two names of one page with the same hue: the later takes it paler.
/// The Activity chart's two views and the Machines page all read this.
pub(crate) fn project_colours(names: &[String]) -> Vec<&'static str> {
    let mut given = BTreeSet::new();
    names
        .iter()
        .map(|p| {
            if p == FLEET {
                return FLEET_COLOR;
            }
            let hash = p.chars().fold(HUE_SEED, |h, c| (h ^ c as u32).wrapping_mul(16_777_619));
            let hue = ((hash ^ (hash >> 15)) % HUES as u32) as usize;
            PROJECT_COLORS[if given.insert(hue) { hue } else { hue + HUES }]
        })
        .collect()
}

/// One hue each for names that are no project (model families, the busiest agents), in the order given.
pub(crate) fn hue(place: usize) -> &'static str { PROJECT_COLORS[place % PROJECT_COLORS.len()] }

/// The register's project word as the page says it: fleet's own rooms and lanes are all "fleet".
pub(crate) fn project_name(word: &str) -> String {
    match word {
        "" | "-" => "no project".into(),
        w if w == FLEET || w.starts_with("fleet-") => FLEET.into(),
        w => w.to_owned(),
    }
}

/// One agent in one half hour, as means over the half hour's samples.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cell {
    pub running: f64,
    /// The agent's own limit; None where it had none ([`Cell::free`]) or the record does not say it.
    pub allowed: Option<f64>,
    /// No real limit at some time of this half hour.
    pub free: bool,
    /// What the record had said, where this half hour was counted again.
    pub was: Option<f64>,
    /// The limit was read back from the settings' history, not from the record.
    pub read_back: bool,
}

pub(crate) struct Agent {
    pub name: String,
    pub project: String,
    pub family: String,
    pub halves: BTreeMap<i64, Cell>,
    /// Why some of its half hours were counted again, in the corrections' words.
    pub why: String,
}

/// One agent at the newest sample: what it runs and its own limit (None as in [`Cell::allowed`]).
pub(crate) struct AgentNow { pub running: i64, pub allowed: Option<i64>, pub free: bool }

/// Everything the lanes view draws from, for any range, group and choice.
#[derive(Default)]
pub(crate) struct Lanes {
    /// The samples each half hour holds; a half hour without one is not here.
    pub samples: BTreeMap<i64, i64>,
    /// In the order of their names.
    pub agents: Vec<Agent>,
    pub newest_at: Option<f64>,
    pub now: BTreeMap<String, AgentNow>,
}

/// The corrections beside the record (absent on most installations): a line a half hour or longer, `{from, to, agent,
/// running?, allowed?, why?}`, and a line a mark, `{at, title}`. Every word about this machine's history is in it. The record itself stays as it was written.
const FIXES: &str = "lane-corrections.jsonl";

struct Fix { from: i64, to: i64, agent: String, running: Option<f64>, allowed: Option<f64>, why: String }

fn fixes(state: &Path) -> (Vec<Fix>, Vec<Value>) {
    let Ok(bytes) = read_cached_bounded_bytes(&state.join(FIXES), 1 << 20) else { return Default::default() };
    let (mut out, mut marks) = (Vec::new(), Vec::new());
    for row in bytes.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<Value>(l).ok()) {
        if row["title"].is_string() && row["at"].is_i64() {
            marks.push(json!({"at": row["at"], "title": row["title"]}));
        } else if let (Some(from), Some(to), Some(agent)) = (row["from"].as_i64(), row["to"].as_i64(), row["agent"].as_str()) {
            out.push(Fix { from, to, agent: agent.to_owned(), running: row["running"].as_f64(), allowed: row["allowed"].as_f64(), why: row["why"].as_str().unwrap_or("the record was wrong").to_owned() });
        }
    }
    (out, marks)
}

/// The record read so far: the roll-up once, then the ring's own rows, only what was appended since the last draw.
struct Held {
    ino: u64,
    off: u64,
    halves: BTreeMap<i64, HalfHour>,
    newest: Value,
    lanes: Arc<Lanes>,
}

static HELD: Mutex<BTreeMap<PathBuf, Held>> = Mutex::new(BTreeMap::new());

/// The lanes under the word [`enrich`] put in the page's reading.
pub(crate) fn held(record: &str) -> Option<Arc<Lanes>> {
    let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    held.iter().find(|(path, _)| word_of(path) == record).map(|(_, h)| h.lanes.clone())
}

/// A record's word in the page's reading, which names no folder.
fn word_of(path: &Path) -> String { fleetd_infra::crypto::sha256_hex(path.as_os_str().as_encoded_bytes())[..16].to_owned() }

fn read_lanes(state: &Path, now: f64, fixes: &[Fix]) -> Result<Arc<Lanes>, String> {
    let why = |e: std::io::Error| format!("the lane record did not read: {e}");
    let path = state.join(LEDGER);
    let mut file = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true).map_err(why)?;
    let meta = file.metadata().map_err(why)?;
    let mut lock = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    let known = lock.remove(&path).filter(|h| h.ino == meta.ino() && h.off <= meta.len());
    let (mut held, fresh) = match known {
        Some(held) => {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(held.off)).map_err(why)?;
            file.take(32 << 20).read_to_end(&mut bytes).map_err(why)?;
            let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            let rows = bytes[..end].split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice(l).ok()).collect::<Vec<Value>>();
            (Held { off: held.off + end as u64, ..held }, rows)
        }
        None => {
            // A roll-up that does not read costs the days before the ring, not the page.
            let mut halves = half_hours(state).unwrap_or_default();
            halves.retain(|_, h| h.samples > 0);
            // Its newest half hour is counted from the ring again, so the newest sample is always among the rows.
            let since = halves.pop_last().map_or(i64::MIN, |(at, _)| at);
            let (rows, off) = rows_since(&mut file, meta.len(), since).map_err(why)?;
            (Held { ino: meta.ino(), off, halves, newest: Value::Null, lanes: Arc::default() }, rows)
        }
    };
    fold(&mut held.halves, &fresh);
    let oldest = half_hour_of(now) - HALF_HOURS_KEPT as i64 * HALF_HOUR_S;
    held.halves.retain(|at, h| *at >= oldest && h.samples > 0);
    if let Some(row) = fresh.into_iter().next_back() {
        held.newest = row;
    }
    held.lanes = Arc::new(build(&held.halves, &held.newest, fixes));
    let lanes = held.lanes.clone();
    lock.insert(path, held);
    Ok(lanes)
}

fn build(halves: &BTreeMap<i64, HalfHour>, newest: &Value, fixes: &[Fix]) -> Lanes {
    let mut agents: BTreeMap<&str, Agent> = BTreeMap::new();
    for (at, half) in halves {
        for (name, s) in &half.seats {
            let a = agents.entry(name).or_insert_with(|| Agent { name: name.clone(), project: String::new(), family: String::new(), halves: BTreeMap::new(), why: String::new() });
            a.project = project_name(&s.project);
            a.family = s.family.clone();
            let share = |sum: i64, of: i64| sum as f64 / of.max(1) as f64;
            // A limit half its samples do not say is not known; one that says it is as good as the whole.
            let known = s.free == 0 && s.limits * 2 >= s.seen;
            let mut cell = Cell {
                running: share(s.running, half.samples),
                allowed: known.then(|| share(s.limit, s.limits) * share(s.seen, half.samples)),
                free: s.free > 0,
                ..Cell::default()
            };
            for fix in fixes.iter().filter(|f| f.agent == *name && (f.from..f.to).contains(at)) {
                if let Some(n) = fix.running {
                    cell.was = Some(cell.running);
                    cell.running = n;
                    a.why.clone_from(&fix.why);
                }
                if let Some(n) = fix.allowed.filter(|_| s.free == 0) {
                    cell.allowed = Some(n);
                    cell.read_back = true;
                }
            }
            a.halves.insert(*at, cell);
        }
    }
    let now = newest["seats"].as_array().into_iter().flatten().filter_map(|e| {
        let limit = limit_of(e);
        let free = limit.is_some_and(|l| l >= NO_LIMIT_LANES);
        Some((e[0].as_str()?.to_owned(), AgentNow { running: e[3].as_i64()?.max(0), allowed: limit.filter(|_| !free), free }))
    });
    Lanes {
        samples: halves.iter().map(|(at, h)| (*at, h.samples)).collect(),
        now: now.collect(),
        agents: agents.into_values().collect(),
        newest_at: newest["at"].as_f64(),
    }
}

/// A seat's project from its register record, for a seat the ledger does not carry (stat-cached via
/// `read_cached_bounded_bytes` so settled seat records cost 0 rchar on warm `/activity` and `/progress` refills).
fn registered(state_root: &Path, seat: &str) -> Option<String> {
    if seat.contains(['/', '\\']) || seat.starts_with('.') {
        return None;
    }
    let bytes = read_cached_bounded_bytes(&fleetd_seats::record::record_path(state_root, seat), 1 << 20).ok()?;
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
        let at = names.iter().position(|c| c == p).and_then(|i| PROJECT_COLORS.iter().position(|c| *c == colors[i])).unwrap_or(0);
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
    let now = fleetd_infra::time::now_epoch();
    let state = global.join(".state");
    let (fixes, marks) = fixes(&state);
    let lanes = read_lanes(&state, now, &fixes);
    let view = match &lanes {
        Ok(l) => json!({
            "ok": true,
            "record": word_of(&state.join(LEDGER)),
            "newest_at": l.newest_at,
            "newest_is_now": l.newest_at.is_some_and(|at| now - at <= NOW_S),
            "now": l.now.iter().map(|(name, a)| json!({"agent": name, "running": a.running, "allowed": a.allowed, "no_limit": a.free})).collect::<Vec<_>>(),
            "marks": marks,
        }),
        Err(why) => json!({"ok": false, "why": why}),
    };
    data.facts.insert("lanes".into(), view);
    let Some(doc) = data.facts.get("activity").and_then(|a| a.get("doc")).filter(|d| d.is_object()).cloned() else {
        return;
    };
    let mut project_of: BTreeMap<String, String> = BTreeMap::new();
    for a in lanes.iter().flat_map(|l| &l.agents) {
        project_of.insert(a.name.clone(), a.project.clone());
    }
    for seat in doc.get("grid").and_then(Value::as_object).into_iter().flat_map(|g| g.keys()) {
        if !project_of.contains_key(seat) {
            // A seat nothing records: fleet's own if its name says so, else said to have no project.
            let p = registered(state_root, seat).unwrap_or_else(|| project_name(if seat.starts_with("fleet-") { seat } else { "" }));
            project_of.insert(seat.clone(), p);
        }
    }
    let names: Vec<String> =
        project_of.values().filter(|p| *p != FLEET).cloned().collect::<BTreeSet<_>>().into_iter().collect();
    if let Some(named) = regroup(&doc, &project_of, &names, &project_colours(&names)) {
        if let Some(activity) = data.facts.get_mut("activity") {
            activity["doc"] = named;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ALLOWED is an agent's own limit, over the whole time: what an agent ran never stands in for it, neither where it
    /// has no limit nor where the record does not say it; and a half hour counted again keeps what the record had said.
    #[test]
    fn allowed_is_an_agents_own_limit_and_never_what_it_ran() {
        let row = |seats: Value| json!({"at": 1_800.0, "seats": seats});
        let ring = [
            row(json!([
                ["within", "p", "fam", 3, 6, "turn 1 + 2 subagents"],
                ["at-or-over", "p", "fam", 9, 9, "turn 1 + 8 subagents"],
                ["over", "p", "fam", 9, 9, "turn 1 + 8 subagents", 3],
                ["no-limit", "p", "fam", 279, 401, "turn 1 + 278 subagents"]
            ])),
        ];
        let mut halves = BTreeMap::new();
        fold(&mut halves, &ring);
        let cells = |fixes: &[Fix]| -> BTreeMap<String, Cell> { build(&halves, &ring[0], fixes).agents.into_iter().map(|a| (a.name, a.halves[&1_800].clone())).collect() };
        let got = cells(&[]);
        let allowed: Vec<(&str, Option<f64>, bool)> = got.iter().map(|(n, c)| (n.as_str(), c.allowed, c.free)).collect();
        assert_eq!(allowed, [("at-or-over", None, false), ("no-limit", None, true), ("over", Some(3.0), false), ("within", Some(6.0), false)]);
        let fix = |agent: &str, running, allowed| Fix { from: 0, to: 3_600, agent: agent.into(), running, allowed, why: String::new() };
        let got = cells(&[fix("at-or-over", None, Some(4.0)), fix("no-limit", Some(28.0), None)]);
        assert_eq!((got["at-or-over"].allowed, got["no-limit"].running, got["no-limit"].was), (Some(4.0), 28.0, Some(279.0)));
    }

    /// Every project its own colour, the same one whatever else is on the page.
    #[test]
    fn a_project_keeps_its_colour_beside_any_others() {
        let names = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
        let all = names(&["alpha", "beta", "fleet", "gamma", "no project"]);
        let colours = project_colours(&all);
        assert_eq!(colours.iter().collect::<BTreeSet<_>>().len(), all.len(), "{colours:?}");
        assert_eq!(project_colours(&names(&["gamma"]))[0], colours[3]);
    }
}
