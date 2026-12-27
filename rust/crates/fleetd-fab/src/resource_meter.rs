
use crate::store::JobRecord;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `placement.meter_file`: the resource meter file under the state root (an absolute path names another; "" writes none).
pub const METER_FILE: &str = "placement.meter_file";
pub const DEFAULT_METER_FILE: &str = "resource-use.json";
const NODE_EXECUTOR: &str = "fab-nodes";
const LABEL_CHARS: usize = 120;

/// Live half of the capacity meter. Only site totals and node labels enter this
/// projection. No job IDs, commands, project names or history reads under the store lock.
#[derive(Default)]
pub(crate) struct LiveNode {
    samples: usize,
    busy: f64,
    young_jobs: usize,
    young_claimed: u64,
}

impl LiveNode {
    pub(crate) fn observe(&mut self, cores: f64) {
        if cores.is_finite() && cores >= 0.0 {
            self.samples += 1;
            self.busy += cores;
        }
    }

    pub(crate) fn observe_young(&mut self, claimed_cores: u64) {
        self.young_jobs += 1;
        self.young_claimed = self.young_claimed.saturating_add(claimed_cores);
    }
}

pub(crate) struct LiveMeter {
    factor: Option<f64>,
    max_wait: Option<u64>,
    oldest: u64,
    queued: usize,
    fab_waits: Vec<u64>,
    caller_held_count: usize,
    caller_held_oldest: u64,
    /// The oldest wait the queue alarm judges: every one but those for a box kept until a known hour.
    judged_oldest: u64,
    alarm: bool,
    nodes: Vec<Value>,
    lines: Vec<String>,
}

impl LiveMeter {
    pub(crate) fn new<'a>(setting: impl Fn(&str) -> Option<&'a Value>) -> Self {
        // The shipped placement defaults. Invalid overrides cannot prove an alarm.
        let factor = setting("placement.meter_factor").map_or(Some(2.0), Value::as_f64)
            .filter(|f| f.is_finite() && *f >= 1.0);
        let max_wait = setting("placement.meter_queue_max_s").map_or(Some(600), Value::as_u64).filter(|s| *s > 0);
        Self {
            factor, max_wait, oldest: 0, queued: 0, fab_waits: Vec::new(),
            caller_held_count: 0, caller_held_oldest: 0, judged_oldest: 0, alarm: false, nodes: Vec::new(), lines: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn wait(&mut self, seconds: u64) {
        self.wait_fab(seconds);
    }

    pub(crate) fn wait_fab(&mut self, seconds: u64) {
        self.queued += 1;
        self.judged_oldest = self.judged_oldest.max(seconds);
        self.oldest = self.oldest.max(seconds);
        self.fab_waits.push(seconds);
    }

    pub(crate) fn wait_caller_held(&mut self, seconds: u64) {
        self.judged_oldest = self.judged_oldest.max(seconds);
        self.wait_box_kept(seconds);
    }

    /// Its only box is held or booked for others until a known hour (JobEngine::its_box_is_kept): a wait its caller holds,
    /// counted with those, that no alarm is for.
    pub(crate) fn wait_box_kept(&mut self, seconds: u64) {
        self.queued += 1;
        self.oldest = self.oldest.max(seconds);
        self.caller_held_count += 1;
        self.caller_held_oldest = self.caller_held_oldest.max(seconds);
    }

    pub(crate) fn node(&mut self, host: &str, executor: &str, jobs: usize, held: u64, live: &LiveNode) {
        let used = (jobs > 0 && jobs == live.samples && live.busy.is_finite()).then_some(live.busy);
        let red = used.zip(self.factor).is_some_and(|(busy, factor)| {
            // A strict crossing must exceed roundoff from summing nonnegative
            // samples and multiplying by the factor, regardless of job order.
            let claimed = held as f64;
            claimed - factor * busy > claimed * jobs as f64 * f64::EPSILON
        });
        self.alarm |= red;
        let state = if used.is_some() { "LIVE" } else { "UNKNOWN" };
        let (young_jobs, young_claimed, mature_jobs, mature_claimed, mature_used) =
            if live.young_jobs <= jobs && live.young_claimed <= held {
                let m_jobs = jobs - live.young_jobs;
                let m_claimed = held - live.young_claimed;
                let m_used = (m_jobs > 0 && live.samples == m_jobs && live.busy.is_finite()).then_some(live.busy);
                (live.young_jobs, live.young_claimed, m_jobs, m_claimed, m_used)
            } else {
                (0, 0, jobs, held, None)
            };
        self.nodes.push(json!({
            "node": host, "executor": executor, "jobs": jobs, "state": state,
            "claimed": {"cores": held}, "used": {"cores": used}, "busy_samples": live.samples,
            "mature_jobs": mature_jobs, "mature_claimed_cores": mature_claimed, "mature_used_cores": mature_used,
            "young_jobs": young_jobs, "young_claimed_cores": young_claimed,
        }));
        self.lines.push(match used {
            Some(busy) => {
                let mark = if red { "RED" } else { state };
                format!("  {host} {mark} held/used {held}/{busy:.2} cores, {}/{jobs} jobs measured", live.samples)
            }
            None if jobs == 0 => format!("  {host} no job running"),
            None => format!("  {host} held {held} cores, use not measured yet ({}/{jobs} jobs measured)", live.samples),
        });
    }

    pub(crate) fn finish(mut self, scope: &str, visible: usize) -> Value {
        let queue_state = match self.max_wait {
            Some(limit) if self.judged_oldest >= limit => "RED",
            Some(_) => "OK",
            None => "UNKNOWN",
        };
        let fab_count = self.fab_waits.len();
        let (fab_oldest_s, fab_p95_s) = if fab_count == 0 {
            (None, None)
        } else {
            self.fab_waits.sort_unstable();
            let idx = ((fab_count as f64 * 0.95).ceil() as usize).clamp(1, fab_count) - 1;
            (self.fab_waits.last().copied(), self.fab_waits.get(idx).copied())
        };
        let caller_held_oldest_s = (self.caller_held_count > 0).then_some(self.caller_held_oldest);
        // Without completed-kind coverage, a live alarm is evidence but quiet is not a pass.
        let state = if self.alarm || queue_state == "RED" { "RED" } else { "UNKNOWN" };
        let mut lines = vec![
            if state == "RED" {
                "RESOURCE METER RED: live cores and site queue; completed runs not measured yet".to_owned()
            } else {
                "RESOURCE METER: no alarm in live cores or the queue; completed runs not measured yet".to_owned()
            },
            format!("  queue {queue_state}: {}, oldest {}s, {visible} visible", self.queued, self.oldest),
        ];
        lines.extend(self.lines);
        json!({
            "scope": scope, "state": state, "factor": self.factor, "live_core_alarm": self.alarm,
            "queue": {
                "count": self.queued, "visible": visible, "oldest_s": self.oldest,
                "max_s": self.max_wait, "state": queue_state,
                "fab_count": fab_count, "fab_oldest_s": fab_oldest_s, "fab_p95_s": fab_p95_s,
                "caller_held_count": self.caller_held_count, "caller_held_oldest_s": caller_held_oldest_s,
            },
            "nodes": self.nodes, "kinds": [], "live_kinds": [], "lines": lines,
        })
    }
}

/// One finished run as the meter keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

pub fn fold(doc: &mut Value, run: &MeterRun, runs_kept: usize, max_rows: usize) {
    let _ = fold_changed(doc, run, runs_kept, max_rows);
}

fn fold_changed(doc: &mut Value, run: &MeterRun, runs_kept: usize, max_rows: usize) -> bool {
    let mut changed = false;
    if doc.get("v").and_then(Value::as_u64) != Some(1) || !doc.get("rows").is_some_and(Value::is_object) {
        *doc = json!({ "v": 1, "rows": {} });
        changed = true;
    }
    let Some(rows) = doc.get_mut("rows").and_then(Value::as_object_mut) else { return changed };
    let key = run.key();
    if rows
        .get(&key)
        .and_then(|existing| existing.get("samples"))
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|s| s.get("job").and_then(Value::as_str) == Some(run.job.as_str())))
    {
        return changed;
    }
    let row = rows.entry(key).or_insert_with(|| json!({
        "project": run.project, "repo": run.repo, "kind": run.kind, "executor": run.executor, "node": run.node,
        "label": run.label, "samples": [],
    }));
    if !row.is_object() { *row = json!({ "samples": [] }); }
    let Some(obj) = row.as_object_mut() else { return changed };
    let samples = obj.entry("samples").or_insert_with(|| json!([]));
    if !samples.is_array() { *samples = json!([]); }
    let Some(list) = samples.as_array_mut() else { return changed };
    if list.iter().any(|s| s.get("job").and_then(Value::as_str) == Some(run.job.as_str())) { return changed; }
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
    true
}

/// Runs end on many attempt threads at once: one read-fold-write at a time, or a fold reads the file another is about to
/// replace and drops that run.
static WRITER: Mutex<()> = Mutex::new(());

/// The runs that ended since the meter file was last written, one line each, beside it.
fn runs_path(path: &Path) -> PathBuf { path.with_extension("runs.jsonl") }

/// The runs file is folded in once it is this fraction of the meter file. So a run costs about `1 + FOLD_SHARE`
/// times its own line, however many rows the file keeps.
const FOLD_SHARE: u64 = 16;

/// Keep one finished run: a line in the runs file, or, when that file is long enough for it, a fold of all of them into the
/// meter file. A small or missing meter file is written at every run. A meter file the fold must leave as it is refuses the
/// run (Err, which the caller logs naming the file), so the runs file never grows past its share.
pub fn learn(path: &Path, run: &MeterRun, runs_kept: usize, max_rows: usize, mode: u32) -> Result<(), String> {
    let _one = WRITER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let size = |p: &Path| std::fs::symlink_metadata(p).map_or(0, |m| m.len());
    let mut line = serde_json::to_string(run).map_err(|e| e.to_string())?;
    let runs = runs_path(path);
    if (size(&runs) + line.len() as u64).saturating_mul(FOLD_SHARE) >= size(path) {
        return fold_file(path, Some(run), runs_kept, max_rows, mode);
    }
    // The line break goes first: a line cut short by a crash spoils only itself.
    line.insert(0, '\n');
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    options.open(&runs).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes())).map_err(|e| format!("{}: {e}", runs.display()))
}

/// Fold the runs still in the runs file into the meter file, for a reader of the meter file (engine boot_book).
pub fn settle(path: &Path, runs_kept: usize, max_rows: usize, mode: u32) -> Result<(), String> {
    let _one = WRITER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if runs_path(path).exists() { fold_file(path, None, runs_kept, max_rows, mode) } else { Ok(()) }
}

/// Read the meter file at `path`, fold in the runs file and `run`, and write it back whole (write-then-rename at `mode`).
fn fold_file(path: &Path, run: Option<&MeterRun>, runs_kept: usize, max_rows: usize, mode: u32) -> Result<(), String> {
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
    let runs = runs_path(path);
    let waiting = match fleetd_infra::fs::read_regular(&runs) {
        Ok(raw) => Some(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", runs.display())),
    };
    let mut changed = missing;
    for line in waiting.as_deref().unwrap_or_default().split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice::<MeterRun>(line) {
            Ok(run) => changed |= fold_changed(&mut doc, &run, runs_kept, max_rows),
            Err(e) => eprintln!("fabd: resource meter: a line of {} is dropped: {e}", runs.display()),
        }
    }
    if let Some(run) = run { changed |= fold_changed(&mut doc, run, runs_kept, max_rows); }
    if changed {
        let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
        fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode }).map_err(|e| format!("{e:?}"))?;
    }
    if waiting.is_some() { std::fs::remove_file(&runs).map_err(|e| format!("{}: {e}", runs.display()))?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unread_figure_is_told_in_words() {
        let mut meter = LiveMeter::new(|_| None);
        meter.node("idle", NODE_EXECUTOR, 0, 0, &LiveNode::default());
        meter.node("busy", NODE_EXECUTOR, 2, 8, &LiveNode::default());
        let doc = meter.finish("all", 0);
        assert_eq!(
            doc["lines"],
            json!([
                "RESOURCE METER: no alarm in live cores or the queue; completed runs not measured yet",
                "  queue OK: 0, oldest 0s, 0 visible",
                "  idle no job running",
                "  busy held 8 cores, use not measured yet (0/2 jobs measured)",
            ])
        );
        assert_eq!(doc["state"], "UNKNOWN", "the state a check reads is as it was");
    }

    #[test]
    fn only_complete_live_windows_can_prove_a_core_alarm() {
        let mut live = LiveNode::default();
        let read = |live: &LiveNode, factor: &Value| {
            let mut meter = LiveMeter::new(|k| (k == "placement.meter_factor").then_some(factor));
            meter.node("n1", NODE_EXECUTOR, 2, 8, live);
            meter.finish("all", 0)
        };
        live.observe(1.0);
        let partial = read(&live, &json!(2));
        assert_eq!(partial["state"], "UNKNOWN");
        assert_eq!(partial["nodes"][0]["busy_samples"], 1);
        assert_eq!(partial.pointer("/nodes/0/used/cores"), Some(&Value::Null));
        live.observe(0.0); // Measured zero counts; an absent sample above did not.
        let full = read(&live, &json!(2));
        assert_eq!(full["nodes"][0]["used"]["cores"], 1.0);
        assert_eq!(full["live_core_alarm"], true);
        assert_eq!(full["state"], "RED");
        for factor in [json!(8), json!(0), Value::Null] {
            let quiet = read(&live, &factor);
            assert_eq!(quiet["live_core_alarm"], false);
            assert_eq!(quiet["state"], "UNKNOWN", "no completed history");
        }
    }

    #[test]
    fn live_core_alarm_is_strict_at_the_boundary_in_any_job_order() {
        for (last, expected) in [(0.2, "UNKNOWN"), (0.19, "RED"), (0.21, "UNKNOWN")] {
            for observations in [[0.7, 0.6, last], [0.7, last, 0.6], [last, 0.6, 0.7]] {
                let mut live = LiveNode::default();
                for cores in observations { live.observe(cores); }
                let mut meter = LiveMeter::new(|_| None);
                meter.node("n1", NODE_EXECUTOR, observations.len(), 3, &live);
                let report = meter.finish("all", 0);
                assert_eq!(report["state"], expected, "{observations:?}: {report}");
            }
        }
    }

    #[test]
    fn queue_alarm_obeys_the_configured_boundary_without_terminal_history() {
        let max = json!(42);
        for (age, state) in [(41, "UNKNOWN"), (42, "RED")] {
            let mut meter = LiveMeter::new(|k| (k == "placement.meter_queue_max_s").then_some(&max));
            meter.wait(age);
            meter.wait(1);
            let doc = meter.finish("granted", 0);
            assert_eq!(doc["queue"]["oldest_s"], age);
            assert_eq!(doc["state"], state);
        }
    }

    #[test]
    fn live_meter_emits_mature_node_usage_only_without_non_young_faults_and_classifies_queue() {
        // Mixed mature (2 metered) + young (1 warming) => mature_used_cores populated, state stays UNKNOWN.
        let mut live_ok = LiveNode::default();
        live_ok.observe(6.0);
        live_ok.observe(4.0);
        live_ok.observe_young(8);
        // Mixed mature (2 expected, only 1 metered => 1 non-young fault) + young (1) => mature_used_cores MUST be null.
        let mut live_fault = LiveNode::default();
        live_fault.observe(6.0);
        live_fault.observe_young(8);

        let mut meter = LiveMeter::new(|_| None);
        meter.node("n-ok", NODE_EXECUTOR, 3, 24, &live_ok);
        meter.node("n-fault", NODE_EXECUTOR, 3, 24, &live_fault);
        for w in [10u64, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160, 170, 180, 190, 200] {
            meter.wait_fab(w);
        }
        meter.wait_box_kept(900);
        let doc = meter.finish("granted", 0);

        let n_ok = &doc["nodes"][0];
        assert_eq!(n_ok["state"], "UNKNOWN");
        assert_eq!(n_ok["used"]["cores"], Value::Null);
        assert_eq!(n_ok["mature_jobs"], 2);
        assert_eq!(n_ok["mature_claimed_cores"], 16);
        assert_eq!(n_ok["mature_used_cores"], 10.0);
        assert_eq!(n_ok["young_jobs"], 1);
        assert_eq!(n_ok["young_claimed_cores"], 8);

        let n_fault = &doc["nodes"][1];
        assert_eq!(n_fault["mature_jobs"], 2);
        assert_eq!(n_fault["busy_samples"], 1);
        assert_eq!(n_fault["mature_used_cores"], Value::Null);

        let q = &doc["queue"];
        assert_eq!(q["count"], 21);
        assert_eq!(q["fab_count"], 20);
        assert_eq!(q["fab_oldest_s"], 200);
        assert_eq!(q["fab_p95_s"], 190);
        assert_eq!(q["caller_held_count"], 1);
        assert_eq!(q["caller_held_oldest_s"], 900);
        assert_eq!(q["state"], "OK", "past the bar of 600 s only a job waits whose box is kept until a known hour");
    }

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
    fn a_run_joins_prior_row_for_its_kind_and_node_once_and_rows_stay_bounded() {
        let mut doc = json!({ "v": 1, "witness": { "since": 1 }, "rows": {
            r#"["prj_a", "rep_b", "k1", "fab-nodes", "node-a"]"#: { "project": "prj_a", "repo": "rep_b", "kind": "k1",
                "executor": "fab-nodes", "node": "node-a", "seen": 10, "samples": [{ "job": "prior_job", "at": 10, "used": { "cores": 1.0 } }] }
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

    /// danger: lost-data: the runs that wait, at a crash between the fold and the removal or by a line cut short.
    #[test]
    fn runs_wait_in_their_file_and_a_fold_keeps_each_once() {
        let dir = std::env::temp_dir().join(format!("fleetd-meter-runs-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DEFAULT_METER_FILE);
        let runs = runs_path(&path);
        std::fs::write(&path, json!({ "v": 1, "rows": {}, "witness": "x".repeat(100_000) }).to_string()).unwrap();
        let before = std::fs::read(&path).unwrap();
        for i in 0..5 { learn(&path, &run(&format!("j{i}"), "node-a", f64::from(i)), 9, 512, 0o600).unwrap(); }
        assert_eq!(std::fs::read(&path).unwrap(), before, "five runs wait");
        let waiting = std::fs::read(&runs).unwrap();
        std::fs::write(&runs, [&waiting[..], b"\n{\"project\":"].concat()).unwrap();
        let jobs = || -> Vec<String> {
            let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            doc.pointer("/rows").unwrap().as_object().unwrap().values().flat_map(|r| r["samples"].as_array().unwrap().clone())
                .map(|s| s["job"].as_str().unwrap().to_owned()).collect()
        };
        settle(&path, 9, 512, 0o600).unwrap();
        assert_eq!(jobs(), ["j0", "j1", "j2", "j3", "j4"]);
        assert!(!runs.exists());
        std::fs::write(&runs, &waiting).unwrap();
        settle(&path, 9, 512, 0o600).unwrap();
        assert_eq!(jobs().len(), 5, "folded again after a crash, each run once");
        for i in 5..40 { learn(&path, &run(&format!("j{i}"), "node-a", f64::from(i)), 99, 512, 0o600).unwrap(); }
        assert!(jobs().len() > 5 && std::fs::metadata(&runs).unwrap().len() < 100_000 / FOLD_SHARE, "the runs file is folded at its share");
        let _ = std::fs::remove_dir_all(&dir);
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

    #[cfg(unix)]
    #[test]
    fn duplicate_job_skips_disk_rewrite() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = std::env::temp_dir().join(format!("fleetd-meter-noop-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DEFAULT_METER_FILE);
        learn(&path, &run("j1", "node-a", 10.0), 3, 512, 0o600).unwrap();
        let ino_before = std::fs::metadata(&path).unwrap().ino();
        let bytes_before = std::fs::read(&path).unwrap();

        // Duplicate job id must skip serialization and atomic replacement (0 disk writes).
        learn(&path, &run("j1", "node-a", 11.0), 3, 512, 0o600).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino_before, "duplicate job must not rewrite meter file");
        assert_eq!(std::fs::read(&path).unwrap(), bytes_before);

        // A distinct job id still folds and persists normally.
        learn(&path, &run("j2", "node-a", 12.0), 3, 512, 0o600).unwrap();
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), ino_before, "new job must persist atomically");
        let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let row = &doc["rows"][r#"["prj_a", "rep_b", "k1", "fab-nodes", "node-a"]"#];
        assert_eq!(row["samples"].as_array().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
