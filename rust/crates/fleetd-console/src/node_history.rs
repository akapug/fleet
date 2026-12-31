//! Node history: jobs, cores, memory, load and holds per box over the last days, as the Nodes page draws them (crate::nodes_page).
//!
//! THE REQUEST PATH SPAWNS NOTHING: one bounded no-follow file read, parsed once per written file.

use crate::http::HttpResponse;
use crate::settings::ConsoleSettings;
use fleetd_infra::fs::read_no_follow;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

pub const PATH: &str = "/node-history";
pub const DATA_PATH: &str = "/node-history/history.json";
const DATA_FILE: &str = "history.json";
const SCHEMA: &str = "node-history/1";
/// The columns this reader takes by position, as the document's own `fields` must name them.
const JOB_FIELDS: [&str; 15] = ["node", "start", "end", "cores", "mem_gb", "kind", "project", "exit", "running", "used_cores", "used_mem_gb", "held_cores", "claim_class", "cap_cores", "limit_cores"];
const SAMPLE_FIELDS: [&str; 7] = ["t", "load", "ram_used_gb", "gpu_busy_pct", "gpu_used_gb", "load_pct", "fab_used_cores"];
/// A per-pass reading stands for the time since the pass before it, at most this long; longer is a gap.
const SAMPLE_REACH_S: f64 = 300.0;

/// `console.node_history_dir` with a leading ~ read from HOME.
pub fn dir(settings: &ConsoleSettings) -> PathBuf {
    let raw = settings.node_history_dir.trim();
    match (raw.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(raw),
    }
}

/// Where the document is read from, as the page names its source.
pub(crate) fn data_path(settings: &ConsoleSettings) -> PathBuf { dir(settings).join(DATA_FILE) }

pub(crate) fn read(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    match read_no_follow(path, cap, false) {
        Ok((_, true)) => Err(format!("{}: over the {cap}-byte bound", path.display())),
        Ok((bytes, false)) => Ok(bytes),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// /node-history (a redirect to the Nodes page) and /node-history/history.json (the data); None for any other path.
pub(crate) fn serve(path: &str, query: &Map<String, Value>, settings: &ConsoleSettings, head_only: bool) -> Option<HttpResponse> {
    let respond = |status, content_type: &str, body: Vec<u8>, extra_headers| HttpResponse { status, content_type: content_type.into(), body, extra_headers, head_only };
    if path == PATH || path == "/node-history/" {
        let kept: Vec<String> = ["range", "from", "to"].iter()
            .filter_map(|k| query.get(*k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(|v| format!("{k}={}", crate::pages_b2::qenc(v)))).collect();
        let to = if kept.is_empty() { "/nodes".to_owned() } else { format!("/nodes?{}", kept.join("&")) };
        return Some(respond(302, "text/plain; charset=utf-8", format!("Redirecting to {to}\n").into_bytes(), format!("Location: {to}\r\n")));
    }
    if path == DATA_PATH {
        return Some(match read(&data_path(settings), settings.node_history_max_bytes as u64) {
            Ok(b) => respond(200, "application/json", b, String::new()),
            Err(why) => respond(503, "application/json", serde_json::json!({"state": "UNKNOWN", "why": why}).to_string().into_bytes(), String::new()),
        });
    }
    None
}

/// One job on one box. A None is a column the collector left null, and stays unread. A window holds some hundred thousand of
/// them: its cores and gigabytes are kept as f32.
pub(crate) struct Job {
    pub start: f64,
    pub end: f64,
    /// What admission held for it (the grant where the meter never read it).
    pub claimed: f32,
    pub granted: f32,
    pub mem_gb: f32,
    /// Indexes into `History::kinds` and `History::projects`.
    pub kind: u16,
    pub project: u16,
    pub is_push_proof: bool,
    pub used_cores: Option<f32>,
    pub used_mem_gb: Option<f32>,
    pub capacity: Option<f32>,
    pub limit: Option<f32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct EnergySpan {
    pub kwh: Option<f64>,
    pub cards_kwh: Option<f64>,
    pub not_fab_kwh: Option<f64>,
    pub measured: Option<f64>,
    pub kwh_per_landed_ticket: Option<f64>,
    pub ticket_err: Option<f64>,
    pub landed_core_h_per_kwh: Option<f64>,
    pub landed_tickets: Option<u64>,
    pub where_kwh: BTreeMap<String, f64>,
    pub unpriced_boxes: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct EnergyDay {
    pub from: f64,
    pub to: f64,
    pub kwh: Option<f64>,
    pub kwh_per_landed_ticket: Option<f64>,
    pub landed_core_h_per_kwh: Option<f64>,
    pub landed_tickets: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct WorkPerKwh {
    pub at: Option<f64>,
    pub errors: Vec<String>,
    pub h24: Option<EnergySpan>,
    pub d7: Option<EnergySpan>,
    pub days: Vec<EnergyDay>,
}

/// One vitals pass over one box.
pub(crate) struct Sample { pub t: f64, pub ram_gb: Option<f32>, pub gpu_pct: Option<f32>, pub load_pct: Option<f32>, pub used_cores: Option<f32> }

pub(crate) struct Hold { pub node: String, pub start: f64, pub end: f64, pub holder: String, pub reason: String, pub kind: String }

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct NodeFacts { pub threads: Option<f64>, pub ram_gb: Option<f64>, pub cap_cores: Option<f64> }

/// The document, held as the page asks for it: each box's jobs in the order they started.
pub(crate) struct History {
    pub generated: f64,
    pub window_s: f64,
    pub idle_frac: Option<f64>,
    /// The collector's own failure to read fab's jobs, when it wrote one.
    pub error: Option<String>,
    pub nodes: BTreeMap<String, NodeFacts>,
    pub kinds: Vec<String>,
    pub projects: Vec<String>,
    pub jobs: BTreeMap<String, Vec<Job>>,
    pub samples: BTreeMap<String, Vec<Sample>>,
    pub holds: Vec<Hold>,
    pub held_idle: Vec<Hold>,
    pub work_per_kwh: Option<WorkPerKwh>,
}

/// A string borrowed from the document where it holds no escape.
#[derive(Default, Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

/// A cell of a row whose columns go by position: absent and null alike are None.
fn cell<'de, T: Deserialize<'de>, A: SeqAccess<'de>>(row: &mut A) -> Result<Option<T>, A::Error> { Ok(row.next_element::<Option<T>>()?.flatten()) }

struct JobRow<'a> { node: Text<'a>, kind: Text<'a>, project: Text<'a>, job: Job }

impl<'de: 'a, 'a> Deserialize<'de> for JobRow<'a> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Row<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for Row<'a> {
            type Value = JobRow<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a job row") }
            fn visit_seq<A: SeqAccess<'de>>(self, mut r: A) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                let node: Text = cell(&mut r)?.ok_or_else(|| A::Error::custom("a job names no node"))?;
                let start: f64 = cell(&mut r)?.ok_or_else(|| A::Error::custom("a job has no start"))?;
                let end: f64 = cell(&mut r)?.ok_or_else(|| A::Error::custom("a job has no end"))?;
                let granted: f32 = cell(&mut r)?.unwrap_or(0.0);
                let mem_gb: f32 = cell(&mut r)?.unwrap_or(0.0);
                let kind: Text = cell(&mut r)?.unwrap_or_default();
                let project: Text = cell(&mut r)?.unwrap_or_default();
                for _ in 0..2 { r.next_element::<IgnoredAny>()?; } // exit and running, which no page reads
                let (used_cores, used_mem_gb, held): (Option<f32>, Option<f32>, Option<f32>) = (cell(&mut r)?, cell(&mut r)?, cell(&mut r)?);
                let claim_class: Option<Text> = cell(&mut r)?;
                let (capacity, limit) = (cell(&mut r)?, cell(&mut r)?);
                while r.next_element::<IgnoredAny>()?.is_some() {}
                let job = Job {
                    start, end, granted, mem_gb, capacity, limit, kind: 0, project: 0,
                    is_push_proof: claim_class.as_ref().is_some_and(|c| c.0 == "push-proof"),
                    claimed: held.unwrap_or(granted),
                    used_cores: used_cores.filter(|v| *v > 0.0), used_mem_gb: used_mem_gb.filter(|v| *v > 0.0),
                };
                Ok(JobRow { node, kind, project, job })
            }
        }
        d.deserialize_seq(Row(std::marker::PhantomData))
    }
}

/// A sample row, longer on newer passes; only the named columns are kept.
struct SampleRow(Option<Sample>);

impl<'de> Deserialize<'de> for SampleRow {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Row;
        impl<'de> Visitor<'de> for Row {
            type Value = SampleRow;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a sample row") }
            fn visit_seq<A: SeqAccess<'de>>(self, mut r: A) -> Result<SampleRow, A::Error> {
                let mut c = [None::<f64>; 7];
                for v in &mut c { *v = cell(&mut r)?; }
                while r.next_element::<IgnoredAny>()?.is_some() {}
                let kept = |i: usize| c[i].map(|v| v as f32);
                Ok(SampleRow(c[0].map(|t| Sample { t, ram_gb: kept(2), gpu_pct: kept(3), load_pct: kept(5), used_cores: kept(6) })))
            }
        }
        d.deserialize_seq(Row)
    }
}

#[derive(Deserialize)]
struct Document<'a> {
    schema: String,
    generated: f64,
    #[serde(default)]
    window_s: f64,
    #[serde(default)]
    idle_frac: Option<f64>,
    #[serde(default)]
    source: Value,
    fields: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    nodes: BTreeMap<String, NodeFacts>,
    #[serde(borrow)]
    jobs: Vec<JobRow<'a>>,
    #[serde(default)]
    samples: BTreeMap<String, Vec<SampleRow>>,
    #[serde(default)]
    holds: Vec<Vec<Value>>,
    #[serde(default)]
    held_idle: Vec<Vec<Value>>,
    #[serde(default)]
    work_per_kwh: Option<WorkPerKwh>,
}

fn hold(row: &[Value]) -> Option<Hold> {
    let text = |i: usize| row.get(i).and_then(Value::as_str).unwrap_or("").to_owned();
    Some(Hold { node: text(0), start: row.get(1)?.as_f64()?, end: row.get(2)?.as_f64()?, holder: text(3), reason: text(4), kind: text(5) })
}

fn index(names: &mut Vec<String>, seen: &str) -> u16 {
    let at = names.iter().position(|n| n == seen).unwrap_or_else(|| { names.push(seen.to_owned()); names.len() - 1 });
    u16::try_from(at).unwrap_or(u16::MAX)
}

fn parse(bytes: &[u8]) -> Result<History, String> {
    let doc: Document = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if doc.schema != SCHEMA { return Err(format!("its schema is {}, not {SCHEMA}", doc.schema)); }
    for (table, want) in [("jobs", &JOB_FIELDS[..]), ("samples", &SAMPLE_FIELDS[..])] {
        let have = doc.fields.get(table).map_or(&[][..], Vec::as_slice);
        if have.len() < want.len() || have.iter().zip(want).any(|(h, w)| h != w) { return Err(format!("its {table} columns are {}, not {}", have.join(" "), want.join(" "))); }
    }
    let (mut kinds, mut projects, mut jobs) = (Vec::new(), Vec::new(), BTreeMap::<String, Vec<Job>>::new());
    for row in doc.jobs {
        let mut job = row.job;
        job.kind = index(&mut kinds, &row.kind.0);
        job.project = index(&mut projects, &row.project.0);
        match jobs.get_mut(row.node.0.as_ref()) { Some(list) => list.push(job), None => { jobs.insert(row.node.0.into_owned(), vec![job]); } }
    }
    for list in jobs.values_mut() {
        list.sort_by(|a, b| a.start.total_cmp(&b.start));
        list.shrink_to_fit();
    }
    let samples = doc.samples.into_iter().map(|(node, rows)| {
        let mut rows: Vec<Sample> = rows.into_iter().filter_map(|r| r.0).collect();
        rows.sort_by(|a, b| a.t.total_cmp(&b.t));
        rows.shrink_to_fit();
        (node, rows)
    }).collect();
    Ok(History {
        generated: doc.generated, window_s: doc.window_s, idle_frac: doc.idle_frac,
        error: doc.source.get("error").and_then(Value::as_str).map(str::to_owned),
        nodes: doc.nodes, kinds, projects, jobs, samples,
        holds: doc.holds.iter().filter_map(|r| hold(r)).collect(), held_idle: doc.held_idle.iter().filter_map(|r| hold(r)).collect(),
        work_per_kwh: doc.work_per_kwh,
    })
}

type Held = (PathBuf, SystemTime, u64, Result<Arc<History>, String>);
/// The one parsed document, with the file it was read from as it then was.
static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// A history written longer ago than this says so; its collector runs every couple of minutes.
pub(crate) const STALE_S: f64 = 900.0;
const NOT_KEPT: &str = "No history of the machines is kept here yet, so there are no charts.";
const DID_NOT_READ: &str = "The history of the machines did not read, so there are no charts. Reload the page in a minute.";
/// A newer file is being read beside: one at a time.
static RENEWING: AtomicBool = AtomicBool::new(false);

fn read_doc(path: &Path, cap: u64) -> Result<Arc<History>, String> {
    read(path, cap).and_then(|bytes| parse(&bytes).map_err(|why| format!("{}: {why}", path.display()))).map(Arc::new)
}

/// The history document, parsed once per written file, or why there is none. While a newer file is parsed beside, a draw
/// takes the one held, unless that one is old enough to be called stale.
pub(crate) fn load(settings: &ConsoleSettings) -> Result<Arc<History>, String> {
    let path = data_path(settings);
    let meta = std::fs::symlink_metadata(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => NOT_KEPT.to_owned(),
        _ => DID_NOT_READ.to_owned(),
    })?;
    let (at, len) = (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len());
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((p, t, n, doc)) = held.as_ref() {
        if *p == path && *t == at && *n == len { return doc.clone().map_err(|_| DID_NOT_READ.to_owned()); }
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(f64::MAX, |d| d.as_secs_f64());
        if let Some(last) = doc.as_ref().ok().filter(|h| *p == path && now - h.generated < STALE_S) {
            let last = Arc::clone(last);
            if !RENEWING.swap(true, Ordering::SeqCst) {
                let cap = settings.node_history_max_bytes as u64;
                let spawned = std::thread::Builder::new().name("fleetd-console-fill".into()).spawn(move || {
                    let doc = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        fleetd_infra::dutyio::fold("fleetd-console-fill", || read_doc(&path, cap))
                    }));
                    if let Ok(doc) = doc { *HELD.lock().unwrap_or_else(PoisonError::into_inner) = Some((path, at, len, doc)); }
                    RENEWING.store(false, Ordering::SeqCst);
                });
                if spawned.is_err() { RENEWING.store(false, Ordering::SeqCst); }
            }
            return Ok(last);
        }
    }
    *held = None;
    let doc = read_doc(&path, settings.node_history_max_bytes as u64).map_err(|_| DID_NOT_READ.to_owned());
    *held = Some((path, at, len, doc.clone()));
    doc
}

/// The times a chart covers, cut into equal buckets.
#[derive(Clone, Copy)]
pub(crate) struct Window { pub from: f64, pub to: f64, pub buckets: usize }

impl Window {
    fn width(&self) -> f64 { (self.to - self.from) / self.buckets.max(1) as f64 }
    fn start(&self, i: usize) -> f64 { self.from + i as f64 * self.width() }
    /// How much of `start..end` falls in the window, seconds.
    pub fn overlap(&self, start: f64, end: f64) -> f64 { (end.min(self.to) - start.max(self.from)).max(0.0) }
    /// Every bucket `start..end` touches, with the seconds it covers there.
    fn spread(&self, start: f64, end: f64, mut put: impl FnMut(usize, f64)) {
        let (s, e, width) = (start.max(self.from), end.min(self.to), self.width());
        if e <= s || width <= 0.0 { return; }
        let last = (((e - self.from) / width) as usize).min(self.buckets.saturating_sub(1));
        for i in ((s - self.from) / width) as usize..=last {
            let covered = e.min(self.start(i + 1)) - s.max(self.start(i));
            if covered > 0.0 { put(i, covered); }
        }
    }
}

impl History {
    pub fn jobs_of(&self, node: &str) -> &[Job] { self.jobs.get(node).map_or(&[], Vec::as_slice) }

    /// The document says something about a bucket only inside its own window.
    fn covered(&self, w: &Window, i: usize) -> bool { w.start(i + 1) > self.generated - self.window_s && w.start(i) < self.generated }

    /// The time-weighted sum of `value` over the jobs of each group, per bucket. fab books every job, so a covered bucket
    /// without one is a 0 that was read.
    pub fn stack(&self, w: &Window, jobs: &[&Job], groups: usize, value: impl Fn(&Job) -> f32, group: impl Fn(&Job) -> usize) -> Vec<Vec<Option<f64>>> {
        let mut out: Vec<Vec<Option<f64>>> = (0..groups.max(1)).map(|_| (0..w.buckets).map(|i| self.covered(w, i).then_some(0.0)).collect()).collect();
        for j in jobs {
            let (v, row) = (f64::from(value(j)), &mut out[group(j).min(groups.saturating_sub(1))]);
            w.spread(j.start, j.end, |i, s| { if let Some(at) = row[i].as_mut() { *at += v * s / w.width(); } });
        }
        out
    }

    /// The same sum over only the jobs whose value was metered: a bucket no metered job touched is unread, not 0.
    pub fn metered(&self, w: &Window, jobs: &[&Job], value: impl Fn(&Job) -> Option<f32>) -> Vec<Option<f64>> {
        let mut out = vec![None::<f64>; w.buckets];
        for j in jobs {
            let Some(v) = value(j).map(f64::from) else { continue };
            w.spread(j.start, j.end, |i, s| *out[i].get_or_insert(0.0) += v * s / w.width());
        }
        out
    }

    /// One column of a box's samples, per bucket: the time-weighted mean of the passes that reach into it.
    pub fn sampled(&self, w: &Window, node: &str, value: impl Fn(&Sample) -> Option<f32>) -> Vec<Option<f64>> {
        let mut sum = vec![(0.0, 0.0); w.buckets];
        let mut before = None::<f64>;
        for s in self.samples.get(node).into_iter().flatten() {
            let Some(v) = value(s).map(f64::from) else { continue };
            let from = before.map_or(s.t - 120.0, |b| b.max(s.t - SAMPLE_REACH_S));
            w.spread(from, s.t, |i, covered| { sum[i].0 += v * covered; sum[i].1 += covered; });
            before = Some(s.t);
        }
        sum.into_iter().map(|(v, covered)| (covered > 0.0).then(|| v / covered)).collect()
    }

    /// Capacity and claim limit, which move: each bucket holds the newest placement's capacity up to it and the highest
    /// limit a placement in it read, never under the capacity.
    pub fn capacity(&self, w: &Window, node: &str) -> (Vec<Option<f64>>, Vec<Option<f64>>) {
        let mut placed = self.jobs_of(node).iter().filter(|j| j.capacity.is_some()).peekable();
        let mut now = placed.peek().and_then(|j| j.capacity).map(f64::from).or_else(|| self.nodes.get(node).and_then(|n| n.cap_cores));
        (0..w.buckets).map(|i| {
            let mut limit = None::<f64>;
            while let Some(j) = placed.next_if(|j| j.start < w.start(i + 1)) {
                now = j.capacity.map(f64::from);
                if j.start >= w.start(i) { limit = match (limit, j.limit.map(f64::from)) { (Some(a), Some(b)) => Some(a.max(b)), (a, b) => b.or(a) }; }
            }
            if !self.covered(w, i) { return (None, None); }
            (now, now.map(|c| limit.map_or(c, |l| l.max(c))))
        }).unzip()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(dir: &Path) -> ConsoleSettings {
        ConsoleSettings { node_history_dir: dir.to_string_lossy().into_owned(), ..Default::default() }
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-node-history-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn document() -> Value {
        json!({
            "schema": SCHEMA, "generated": 1000.0, "window_s": 1000, "idle_frac": 0.1, "source": {"error": null},
            "fields": {"jobs": JOB_FIELDS, "samples": SAMPLE_FIELDS},
            "nodes": {"box-a": {"threads": 8, "ram_gb": 31, "cap_cores": 7.0}},
            "jobs": [["box-a", 200.0, 400.0, 4.0, 2.0, "TEST", "p\"q", 0, 0, 1.5, 0.0, 3.0, "", 7.0, 9.0], ["box-a", 100.0, 200.0, 2.0, 1.0, "BUILD", "r"]],
            "samples": {"box-a": [[100, 1.0, 5.0, null, null, 12.5, 0.0], [1000, 1.0, 6.0, null, null, 50.0, null, 1, 2]]},
            "holds": [["box-a", 500, 600, "me", "rest", "maint"]], "held_idle": [],
        })
    }

    #[test]
    fn serves_the_document_and_sends_the_old_page_to_nodes_with_its_range() {
        let d = scratch("ok");
        std::fs::write(d.join("history.json"), r#"{"jobs":[["gate-host-a",1,2,4.0]]}"#).unwrap();
        let s = settings(&d);
        let ask = |v: Value| v.as_object().cloned().unwrap();
        for (query, to) in [
            (json!({}), "/nodes"), (json!({"range": "7d", "x": "1"}), "/nodes?range=7d"),
            (json!({"from": "2026-12-20T10:00", "to": "a&b\r\n"}), "/nodes?from=2026-12-20T10%3A00&to=a%26b"),
        ] {
            for path in ["/node-history", "/node-history/"] {
                let page = serve(path, &ask(query.clone()), &s, false).unwrap();
                assert_eq!((page.status, page.extra_headers), (302, format!("Location: {to}\r\n")), "{query}");
            }
        }
        let data = serve("/node-history/history.json", &Map::new(), &s, false).unwrap();
        assert_eq!((data.status, data.body), (200, br#"{"jobs":[["gate-host-a",1,2,4.0]]}"#.to_vec()));
        assert!(serve("/nodes", &Map::new(), &s, false).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_document_that_does_not_read_is_said_in_words() {
        let d = scratch("missing");
        let mut s = settings(&d);
        let data = serve("/node-history/history.json", &Map::new(), &s, false).unwrap();
        let v: Value = serde_json::from_slice(&data.body).unwrap();
        assert_eq!((data.status, v["state"].as_str()), (503, Some("UNKNOWN")));
        assert!(v["why"].as_str().unwrap().contains("history.json"));

        let why = |s: &ConsoleSettings| load(s).err().expect("no history");
        assert_eq!(why(&s), NOT_KEPT, "a missing file says none is kept yet");
        let mut moved = document();
        moved["fields"]["jobs"] = json!(["start", "node"]);
        for body in ["{".to_owned(), json!({"schema": SCHEMA}).to_string(), moved.to_string()] {
            std::fs::write(d.join("history.json"), &body).unwrap();
            assert_eq!(why(&s), DID_NOT_READ, "{body}");
        }
        std::fs::write(d.join("history.json"), document().to_string()).unwrap();
        assert!(load(&s).is_ok());
        s.node_history_max_bytes = 10;
        std::fs::write(d.join("history.json"), document().to_string() + " ").unwrap();
        assert_eq!(why(&s), DID_NOT_READ, "over the byte bound says the same words");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Jobs are booked, so a bucket without one is 0; samples and metered use are read, so a bucket without one is a gap;
    /// before the document's own window nothing is known.
    #[test]
    fn a_bucket_without_a_reading_is_a_gap_and_one_that_read_zero_is_zero() {
        let h = parse(document().to_string().as_bytes()).unwrap();
        let w = Window { from: -200.0, to: 1000.0, buckets: 12 };
        let jobs: Vec<&Job> = h.jobs_of("box-a").iter().collect();
        assert_eq!((h.projects.join("|"), jobs[0].claimed, jobs[1].claimed), ("p\"q|r".to_owned(), 2.0, 3.0), "the held claim, else the grant");
        let claimed = h.stack(&w, &jobs, 1, |j| j.claimed, |_| 0).remove(0);
        assert_eq!(claimed[..7], [None, None, Some(0.0), Some(2.0), Some(3.0), Some(3.0), Some(0.0)]);
        let used = h.metered(&w, &jobs, |j| j.used_cores);
        assert_eq!(used[2..7], [None, None, Some(1.5), Some(1.5), None]);
        let cores = h.sampled(&w, "box-a", |s| s.used_cores);
        assert_eq!((cores[2], cores[3], cores[11]), (Some(0.0), None, None), "a read 0 is 0; no pass and a null are gaps: {cores:?}");
        let load = h.sampled(&w, "box-a", |s| s.load_pct);
        assert_eq!((load[2], load[5], load[9], load[11]), (Some(12.5), None, Some(50.0), Some(50.0)), "a pass reaches back 300 s at most: {load:?}");
        let (cap, limit) = h.capacity(&w, "box-a");
        assert_eq!((cap[1], cap[2], limit[2], limit[4], limit[6]), (None, Some(7.0), Some(7.0), Some(9.0), Some(7.0)));
    }
}
