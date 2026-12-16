//! fabd's resource meter file: one row per (project, repo, kind, executor, node) with that kind's last runs there, each
//! the cores it was granted and used, its memory and scratch, and its wall (gen3 fleet-gen3-archive fabd/resourceuse.py
//! `Book.learn`, `<state root>/resource-use.json`, v 1). Gen3 wrote it at every finished run until the gen5 cutover
//! (12-10 16:52Z, its mtime 12-10 08:52 PT); gen5 read it only as the scratch seed (engine.rs
//! `placement.scratch_seed_file`), so fab/bin/node-history's used-of-claimed (`fetch_used`, `meter_rows`:
//! `rows.*.samples[].{job, used.cores, used.memory_bytes, claimed.cores}`) went blind. This restores the writer, in the
//! same file and shape: a gen5 run lands in the row gen3's runs of the same kind and node kept, and the seed reader
//! (compiler_use::gen3_samples) reads both, skipping a gen5 job the store already folds (engine boot_book).
//!
//! Bounded as gen3 bounded it: a row keeps its last `placement.meter_runs` (or `placement.learned_claim_runs`, the larger)
//! runs and the file its `placement.meter_max_rows` rows that learned last; `placement.meter_file` names the file
//! (relative to the state root, "" writes none).

use crate::store::JobRecord;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `placement.meter_file`: the resource meter file under the state root (an absolute path names another; "" writes none).
pub const METER_FILE: &str = "placement.meter_file";
/// gen3's own file, where node-history reads it and where gen5's scratch seed reads it.
pub const DEFAULT_METER_FILE: &str = "resource-use.json";
/// gen3's executor name for a node job (its rows' fifth-but-one key): a gen5 run of a kind joins gen3's row for it.
const NODE_EXECUTOR: &str = "fab-nodes";
/// gen3 `label`: the command's first characters, for a person reading the row.
const LABEL_CHARS: usize = 120;

/// One finished run as the meter keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct MeterRun {
    pub project: String, pub repo: String, pub kind: String, pub family: Option<String>, pub label: String,
    pub executor: String, pub node: String, pub job: String,
    /// When it ended, epoch seconds.
    pub at_s: f64,
    /// Its wall from its attempt's start to its end, seconds.
    pub wall_s: f64,
    /// The cores it held at its end (its grant after any release) and the cores it asked for.
    pub claimed_cores: f64, pub asked_cores: f64,
    /// Its CPU over its wall (cpu_s / wall_s), None when its CPU was not read: unknown, never 0.
    pub used_cores: Option<f64>,
    pub memory_bytes: Option<u64>, pub scratch_bytes: Option<u64>,
    pub compiler_use: Option<String>, pub scratch_target: Option<String>,
    /// Its use the meter could not see (a docker launch): kept, and marked as gen3 marked it.
    pub unmetered: bool,
}

impl MeterRun {
    /// The run `job` ended on `node`: started at `started_ms`, ended at `finished_ms`, granted `claimed_cores`, its
    /// command's CPU-seconds `cpu_s` and the terminal reading's memory/scratch. None for a run with no wall.
    #[allow(clippy::too_many_arguments)]
    pub fn of(job: &JobRecord, kind: &crate::compiler_use::KindKey, node: &str, started_ms: u64, finished_ms: u64, claimed_cores: u32,
        cpu_s: Option<f64>, memory_bytes: Option<u64>, scratch_bytes: Option<u64>, scratch_target: Option<String>, unmetered: bool) -> Option<Self> {
        if finished_ms <= started_ms || node.is_empty() { return None; }
        let wall_s = (finished_ms - started_ms) as f64 / 1000.0;
        let executor = job.extra.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty() && *s != "local").unwrap_or(NODE_EXECUTOR);
        Some(Self {
            project: kind.project.clone(), repo: kind.repo.clone(), kind: kind.kind.clone(), family: kind.family.clone(),
            label: job.command.join(" ").chars().take(LABEL_CHARS).collect(), executor: executor.to_owned(), node: node.to_owned(),
            job: job.job_id.clone(), at_s: finished_ms as f64 / 1000.0, wall_s,
            claimed_cores: f64::from(claimed_cores), asked_cores: f64::from(job.max_cores.max(claimed_cores)),
            used_cores: cpu_s.filter(|c| c.is_finite() && *c >= 0.0).map(|c| c / wall_s),
            memory_bytes, scratch_bytes,
            compiler_use: job.extra.get("compiler_use").and_then(Value::as_str).map(str::to_owned),
            scratch_target, unmetered,
        })
    }

    /// gen3's row key: `json.dumps([project, repo, kind, executor, node])`, Python's separators, so a gen5 run joins the
    /// row gen3 kept for the same kind and node.
    fn key(&self) -> String {
        let words: Vec<String> = [&self.project, &self.repo, &self.kind, &self.executor, &self.node].iter()
            .map(|w| serde_json::to_string(w).unwrap_or_default()).collect();
        format!("[{}]", words.join(", "))
    }

    fn sample(&self) -> Value {
        let mut s = json!({
            "job": self.job, "at": self.at_s, "wall_s": self.wall_s,
            "claimed": { "cores": self.claimed_cores }, "asked": { "cores": self.asked_cores },
            "used": { "cores": self.used_cores, "memory_bytes": self.memory_bytes, "scratch_bytes": self.scratch_bytes },
        });
        if let Some(c) = &self.compiler_use { s["compiler_use"] = json!(c); }
        if let Some(t) = &self.scratch_target { s["scratch_target"] = json!(t); }
        if self.unmetered { s["unmetered"] = json!(["docker"]); }
        s
    }
}

/// The meter file `setting` names under `data_dir` (the state root), or None when it is "".
pub fn path_of(data_dir: &Path, setting: Option<&Value>) -> Option<PathBuf> {
    let name = setting.and_then(Value::as_str).unwrap_or(DEFAULT_METER_FILE);
    (!name.is_empty()).then(|| data_dir.join(name))
}

/// Fold one run into the meter document `doc` (gen3 Book.learn): its row is made or found, a job already sampled there is
/// not sampled twice, the row keeps its last `runs_kept` runs and the document its `max_rows` rows that learned last.
/// Every other member of the document (gen3's `witness`, `occupancy`, `spans`) stays as it was.
pub fn fold(doc: &mut Value, run: &MeterRun, runs_kept: usize, max_rows: usize) {
    if doc.get("v").and_then(Value::as_u64) != Some(1) || !doc.get("rows").is_some_and(Value::is_object) {
        *doc = json!({ "v": 1, "rows": {} });
    }
    let Some(rows) = doc.get_mut("rows").and_then(Value::as_object_mut) else { return };
    let row = rows.entry(run.key()).or_insert_with(|| json!({
        "project": run.project, "repo": run.repo, "kind": run.kind, "executor": run.executor, "node": run.node,
        "label": run.label, "samples": [],
    }));
    if !row.is_object() { *row = json!({ "samples": [] }); }
    let Some(obj) = row.as_object_mut() else { return };
    let samples = obj.entry("samples").or_insert_with(|| json!([]));
    if !samples.is_array() { *samples = json!([]); }
    let Some(list) = samples.as_array_mut() else { return };
    if list.iter().any(|s| s.get("job").and_then(Value::as_str) == Some(run.job.as_str())) { return; }
    list.push(run.sample());
    let keep = runs_kept.max(1);
    if list.len() > keep { list.drain(..list.len() - keep); }
    obj.insert("seen".into(), json!(run.at_s));
    if let Some(f) = &run.family { obj.insert("family".into(), json!(f)); }
    let limit = max_rows.max(1);
    if rows.len() > limit {
        let mut by_seen: Vec<(f64, String)> = rows.iter().map(|(k, r)| (r.get("seen").and_then(Value::as_f64).unwrap_or(0.0), k.clone())).collect();
        by_seen.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, k) in by_seen.into_iter().take(rows.len() - limit) { rows.remove(&k); }
    }
}

/// Read the meter file at `path`, fold `run` in, and write it back whole (write-then-rename at `mode`). A missing file
/// starts a new document; one that cannot be read or parsed, or is of another version or shape, is left as it is and the
/// run is not written (Err, which the caller logs naming the file): it may hold gen3's whole history, which a fresh
/// document would replace (gen3's Book._load started empty instead).
pub fn learn(path: &Path, run: &MeterRun, runs_kept: usize, max_rows: usize, mode: u32) -> Result<(), String> {
    // Runs end on many attempt threads at once: one read-fold-write at a time, or a fold reads the file another is about to
    // replace and drops that run.
    static WRITER: Mutex<()> = Mutex::new(());
    let _one = WRITER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mut doc, missing) = match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => (serde_json::from_slice::<Value>(&raw).map_err(|e| format!("unparsable, left as it is: {e}"))?, false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Value::Object(Map::new()), true),
        Err(e) => return Err(format!("unreadable, left as it is: {e}")),
    };
    // A document of another version or shape than this writer's (v 1, rows an object) is history it cannot fold into:
    // left as it is, never replaced by a fresh one (fold would). Only a missing file starts fresh.
    let known = missing
        || (doc.get("v").and_then(Value::as_u64) == Some(1) && doc.get("rows").is_some_and(Value::is_object));
    if !known {
        return Err(format!("not a v 1 meter document (v {}), left as it is", doc.get("v").map_or_else(|| "none".to_owned(), Value::to_string)));
    }
    fold(&mut doc, run, runs_kept, max_rows);
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|e| format!("{e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(job: &str, node: &str, at: f64) -> MeterRun {
        MeterRun {
            project: "prj_a".into(), repo: "rep_b".into(), kind: "k1".into(), family: Some("cargo".into()), label: "cargo test".into(),
            executor: NODE_EXECUTOR.into(), node: node.into(), job: job.into(), at_s: at, wall_s: 100.0,
            claimed_cores: 8.0, asked_cores: 8.0, used_cores: Some(3.5), memory_bytes: Some(1 << 30), scratch_bytes: Some(1 << 20),
            compiler_use: Some("rust".into()), scratch_target: Some("cold-room".into()), unmetered: false,
        }
    }

    #[test]
    fn a_meter_read_failure_does_not_replace_existing_history() {
        let dir = std::env::temp_dir().join(format!("fab-meter-read-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(DEFAULT_METER_FILE);
        for original in ["{", r#"{"v":2,"rows":{},"witness":{"since":1}}"#, r#"{"v":1,"rows":[]}"#] {
            std::fs::write(&path, original).unwrap();
            let outcome = learn(&path, &run("j1", "node-a", 10.0), 3, 512, 0o600);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert!(outcome.is_err());
        }
        std::fs::remove_file(&path).unwrap();
        learn(&path, &run("j1", "node-a", 10.0), 3, 512, 0o600).unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["rows"].as_object().unwrap().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_existing_empty_object_file_is_not_mistaken_for_missing() {
        let dir = std::env::temp_dir().join(format!("fab-meter-empty-obj-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(DEFAULT_METER_FILE);
        std::fs::write(&path, "{}").unwrap();
        assert!(learn(&path, &run("j1", "node-a", 10.0), 3, 512, 0o600).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}", "existing {{}} is not missing");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_run_joins_gen3s_row_for_its_kind_and_node_once_and_rows_stay_bounded() {
        let mut doc = json!({ "v": 1, "witness": { "since": 1 }, "rows": {
            r#"["prj_a", "rep_b", "k1", "fab-nodes", "node-a"]"#: { "project": "prj_a", "repo": "rep_b", "kind": "k1",
                "executor": "fab-nodes", "node": "node-a", "seen": 10, "samples": [{ "job": "gen3_job", "at": 10, "used": { "cores": 1.0 } }] }
        }});
        fold(&mut doc, &run("j1", "node-a", 20.0), 3, 512);
        fold(&mut doc, &run("j1", "node-a", 21.0), 3, 512);
        let row = &doc["rows"][r#"["prj_a", "rep_b", "k1", "fab-nodes", "node-a"]"#];
        assert_eq!(row["samples"].as_array().unwrap().len(), 2, "{doc}");
        assert_eq!(row["samples"][1]["used"]["cores"], json!(3.5));
        assert_eq!(row["samples"][1]["claimed"]["cores"], json!(8.0));
        assert_eq!(doc["witness"], json!({ "since": 1 }), "the rest of the document stays");
        for (i, at) in [(2, 30.0), (3, 40.0), (4, 50.0)] { fold(&mut doc, &run(&format!("j{i}"), "node-a", at), 3, 512); }
        let jobs: Vec<&str> = doc["rows"][r#"["prj_a", "rep_b", "k1", "fab-nodes", "node-a"]"#]["samples"].as_array().unwrap()
            .iter().map(|s| s["job"].as_str().unwrap()).collect();
        assert_eq!(jobs, ["j2", "j3", "j4"], "a row keeps its last runs");
        fold(&mut doc, &run("j5", "node-b", 60.0), 3, 1);
        assert_eq!(doc["rows"].as_object().unwrap().len(), 1, "the rows that learned last stay");
        assert!(doc["rows"].as_object().unwrap().keys().next().unwrap().contains("node-b"));
    }

    #[test]
    fn a_missing_file_starts_the_meter_and_an_unparsable_one_is_never_replaced() {
        let dir = std::env::temp_dir().join(format!("fleetd-meter-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DEFAULT_METER_FILE);
        learn(&path, &run("j1", "node-a", 1.0), 3, 512, 0o600).unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["rows"].as_object().unwrap().len(), 1);
        std::fs::write(&path, b"{not json").unwrap();
        assert!(learn(&path, &run("j2", "node-a", 2.0), 3, 512, 0o600).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json", "left as it is");
        // A version or shape this writer does not know is someone's history too: refused, never replaced.
        for other in [&br#"{"v":2,"rows":{"k":{}}}"#[..], br#"{"v":1,"rows":[]}"#, b"[]"] {
            std::fs::write(&path, other).unwrap();
            assert!(learn(&path, &run("j3", "node-a", 3.0), 3, 512, 0o600).is_err(), "{}", String::from_utf8_lossy(other));
            assert_eq!(std::fs::read(&path).unwrap(), other, "left as it is");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
